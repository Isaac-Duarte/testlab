//! Human-in-the-loop (HITL) approval gates, vault-backed secret typing, and headless recording
//! MCP tool handlers.

use lab_core::{GuestTypeSecretRequest, HitlRequest};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{MachineOnlyArgs, parse_args, parse_uuid, resolve_target_machine};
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
) -> CallToolResult {
    let args: GuestRequestHumanArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.reason.trim().is_empty() {
        return CallToolResult::error("'reason' must not be empty.");
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = HitlRequest {
        reason: args.reason,
        action_summary: args.action_summary,
    };
    match client.guest_request_human(m.id, &req).await {
        Ok(approval) => CallToolResult::json_structured(&approval),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: GuestCheckHumanArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let approval_id = match parse_uuid(&args.approval_id, "approval_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match client.guest_check_human(m.id, approval_id).await {
        Ok(approval) => CallToolResult::json_structured(&approval),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: GuestTypeSecretArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.secret_ref.trim().is_empty() {
        return CallToolResult::error("'secret_ref' must not be empty.");
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = GuestTypeSecretRequest {
        secret_ref: args.secret_ref.clone(),
        submit_enter: args.submit_enter,
        intent: args.intent,
    };
    match client.guest_type_secret(m.id, &req).await {
        Ok(Value::Null) => CallToolResult::json_structured(&json!({
            "machine": m.name,
            "secret_ref": args.secret_ref,
            "typed": true,
        })),
        Ok(resp) => CallToolResult::json_structured(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn guest_recording_start<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: MachineOnlyArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match client.guest_recording_start(m.id).await {
        Ok(resp) => CallToolResult::json_structured(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn guest_recording_stop<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: MachineOnlyArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match client.guest_recording_stop(m.id).await {
        Ok(resp) => CallToolResult::json_structured(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}
