//! Direct guest input (unlock, keyboard, mouse, panic input release, clipboard) MCP tool handlers.

use lab_core::{
    ClipboardAction, ClipboardRequest, KeyAction, MouseAction, MouseRequest, SendKeysRequest,
    UnicodeMode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::polling::emit_progress;
use super::{parse_args, resolve_target_machine};
use crate::McpConfig;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestUnlockArgs {
    machine: String,
    #[serde(default, rename = "intent")]
    _intent: Option<String>,
}

pub(super) async fn guest_unlock<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: GuestUnlockArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    emit_progress(
        progress,
        None,
        format!("Unlocking console desktop for '{}'...", m.name),
    );
    match client.guest_unlock(m.id).await {
        Ok(resp) => {
            emit_progress(
                progress,
                None,
                format!("Unlock finished ({}): {}", resp.method, resp.detail),
            );
            CallToolResult::json(&resp)
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SendKeysActionArg {
    Press,
    Down,
    Up,
    Hold,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestSendKeysArgs {
    machine: String,
    #[serde(default)]
    keys: Vec<String>,
    text: Option<String>,
    delay_ms: Option<u32>,
    action: Option<SendKeysActionArg>,
    hold_ms: Option<u32>,
    unicode_mode: Option<UnicodeMode>,
    release_all: Option<bool>,
    intent: Option<String>,
}

pub(super) async fn guest_send_keys<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestSendKeysArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let release_only = args.release_all == Some(true);
    if !release_only && args.keys.is_empty() && args.text.as_deref().is_none_or(str::is_empty) {
        return CallToolResult::error(
            "Provide at least one key in 'keys', non-empty 'text', or set release_all=true.",
        );
    }
    let key_action = match (args.action, args.hold_ms) {
        (Some(SendKeysActionArg::Press), _) => Some(KeyAction::Press),
        (Some(SendKeysActionArg::Down), _) => Some(KeyAction::Down),
        (Some(SendKeysActionArg::Up), _) => Some(KeyAction::Up),
        (Some(SendKeysActionArg::Hold), Some(ms)) if ms > 0 => {
            Some(KeyAction::Hold { hold_ms: ms })
        }
        (Some(SendKeysActionArg::Hold), _) => {
            return CallToolResult::error("action='hold' requires hold_ms >= 1.");
        }
        (None, Some(ms)) if ms > 0 => Some(KeyAction::Hold { hold_ms: ms }),
        (None, _) => None,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = SendKeysRequest {
        keys: args.keys,
        text: args.text,
        delay_ms: args.delay_ms,
        action: key_action,
        hold_ms: args.hold_ms,
        unicode_mode: args.unicode_mode,
        release_all: args.release_all,
        intent: args.intent,
    };
    match client.guest_send_keys(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestMouseArgs {
    machine: String,
    action: MouseAction,
    x: Option<u32>,
    y: Option<u32>,
    target_ref: Option<String>,
    epoch: Option<u64>,
    #[serde(default)]
    modifiers: Vec<String>,
    to_x: Option<u32>,
    to_y: Option<u32>,
    scroll_delta: Option<i32>,
    scroll_dx: Option<i32>,
    screen_width: Option<u32>,
    screen_height: Option<u32>,
    intent: Option<String>,
}

pub(super) async fn guest_mouse<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestMouseArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let has_ref = args
        .target_ref
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty());
    let (x, y) = match (args.x, args.y, has_ref) {
        (Some(x), Some(y), _) => (x, y),
        (None, None, true) => (0, 0),
        _ => {
            return CallToolResult::error(
                "Provide either both 'x' and 'y' pixel coordinates or a non-empty 'target_ref' from guest_ui_tree.",
            );
        }
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = MouseRequest {
        action: args.action,
        x,
        y,
        to_x: args.to_x,
        to_y: args.to_y,
        scroll_delta: args.scroll_delta,
        scroll_dx: args.scroll_dx,
        modifiers: args.modifiers,
        target_ref: args.target_ref,
        epoch: args.epoch,
        intent: args.intent,
        screen_width: args.screen_width,
        screen_height: args.screen_height,
    };
    match client.guest_mouse(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestReleaseInputsArgs {
    machine: String,
    #[serde(default, rename = "intent")]
    _intent: Option<String>,
}

pub(super) async fn guest_release_inputs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestReleaseInputsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match client.guest_release_inputs(m.id).await {
        Ok(Value::Null) => CallToolResult::json_structured(&json!({
            "machine": m.name,
            "released": true,
        })),
        Ok(resp) => CallToolResult::json_structured(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestClipboardArgs {
    machine: String,
    action: ClipboardAction,
    text: Option<String>,
    paste: Option<bool>,
    #[serde(default, rename = "intent")]
    _intent: Option<String>,
}

pub(super) async fn guest_clipboard<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestClipboardArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = ClipboardRequest {
        action: args.action,
        text: args.text,
        paste: args.paste,
    };
    match client.guest_clipboard(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}
