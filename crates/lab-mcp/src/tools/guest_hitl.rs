//! Human-in-the-loop (HITL) approval gates, vault-backed secret typing, and headless recording
//! MCP tool handlers.

use lab_core::{GuestTypeSecretRequest, HitlRequest};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{MachineOnlyArgs, ToolErr, ToolResult, parse_args, parse_uuid, resolve_target_machine};
use crate::McpConfig;
use crate::protocol::CallToolResult;
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestRequestHumanArgs {
    machine: String,
    reason: String,
    action_summary: Option<String>,
}

pub(super) async fn guest_request_human<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GuestRequestHumanArgs = parse_args(args)?;
    if args.reason.trim().is_empty() {
        return Err(ToolErr::msg("'reason' must not be empty."));
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = HitlRequest {
        reason: args.reason,
        action_summary: args.action_summary,
    };
    Ok(CallToolResult::json_structured(
        &client.guest_request_human(m.id, &req).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestCheckHumanArgs {
    machine: String,
    approval_id: String,
}

pub(super) async fn guest_check_human<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GuestCheckHumanArgs = parse_args(args)?;
    let approval_id = parse_uuid(&args.approval_id, "approval_id")?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json_structured(
        &client.guest_check_human(m.id, approval_id).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestTypeSecretArgs {
    machine: String,
    secret_ref: String,
    #[serde(default)]
    submit_enter: bool,
    intent: Option<String>,
}

pub(super) async fn guest_type_secret<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GuestTypeSecretArgs = parse_args(args)?;
    if args.secret_ref.trim().is_empty() {
        return Err(ToolErr::msg("'secret_ref' must not be empty."));
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = GuestTypeSecretRequest {
        secret_ref: args.secret_ref.clone(),
        submit_enter: args.submit_enter,
        intent: args.intent,
    };
    match client.guest_type_secret(m.id, &req).await? {
        Value::Null => Ok(CallToolResult::json_structured(&json!({
            "machine": m.name,
            "secret_ref": args.secret_ref,
            "typed": true,
        }))),
        resp => Ok(CallToolResult::json_structured(&resp)),
    }
}

pub(super) async fn guest_recording_start<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json_structured(
        &client.guest_recording_start(m.id).await?,
    ))
}

pub(super) async fn guest_recording_stop<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json_structured(
        &client.guest_recording_stop(m.id).await?,
    ))
}
