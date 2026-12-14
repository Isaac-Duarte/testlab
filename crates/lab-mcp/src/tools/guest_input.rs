//! Direct guest input (unlock, keyboard, mouse, panic input release, clipboard) MCP tool handlers.

use lab_core::{
    ClipboardAction, ClipboardRequest, KeyAction, MouseAction, MouseRequest, SendKeysRequest,
    UnicodeMode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::polling::emit_progress;
use super::{MachineOnlyArgs, ToolErr, ToolResult, parse_args, resolve_target_machine};
use crate::McpConfig;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

pub(super) async fn guest_unlock<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    emit_progress(
        progress,
        None,
        format!("Unlocking console desktop for '{}'...", m.name),
    );
    let resp = client.guest_unlock(m.id).await?;
    emit_progress(
        progress,
        None,
        format!("Unlock finished ({}): {}", resp.method, resp.detail),
    );
    Ok(CallToolResult::json(&resp))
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
) -> ToolResult {
    let args: GuestSendKeysArgs = parse_args(args)?;
    if args.release_all != Some(true)
        && args.keys.is_empty()
        && args.text.as_deref().is_none_or(str::is_empty)
    {
        return Err(ToolErr::msg(
            "Provide at least one key in 'keys', non-empty 'text', or set release_all=true.",
        ));
    }
    let key_action = match (args.action, args.hold_ms) {
        (Some(SendKeysActionArg::Press), _) => Some(KeyAction::Press),
        (Some(SendKeysActionArg::Down), _) => Some(KeyAction::Down),
        (Some(SendKeysActionArg::Up), _) => Some(KeyAction::Up),
        (Some(SendKeysActionArg::Hold), Some(ms)) if ms > 0 => {
            Some(KeyAction::Hold { hold_ms: ms })
        }
        (Some(SendKeysActionArg::Hold), _) => {
            return Err(ToolErr::msg("action='hold' requires hold_ms >= 1."));
        }
        (None, Some(ms)) if ms > 0 => Some(KeyAction::Hold { hold_ms: ms }),
        (None, _) => None,
    };
    let m = resolve_target_machine(client, config, &args.machine).await?;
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
    Ok(CallToolResult::json(
        &client.guest_send_keys(m.id, &req).await?,
    ))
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
) -> ToolResult {
    let args: GuestMouseArgs = parse_args(args)?;
    let has_ref = args
        .target_ref
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty());
    let (x, y) = match (args.x, args.y, has_ref) {
        (Some(x), Some(y), _) => (x, y),
        (None, None, true) => (0, 0),
        _ => {
            return Err(ToolErr::msg(
                "Provide either both 'x' and 'y' pixel coordinates or a non-empty 'target_ref' from guest_ui_tree.",
            ));
        }
    };
    let m = resolve_target_machine(client, config, &args.machine).await?;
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
    Ok(CallToolResult::json(&client.guest_mouse(m.id, &req).await?))
}

pub(super) async fn guest_release_inputs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    match client.guest_release_inputs(m.id).await? {
        Value::Null => Ok(CallToolResult::json_structured(&json!({
            "machine": m.name,
            "released": true,
        }))),
        resp => Ok(CallToolResult::json_structured(&resp)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestClipboardArgs {
    machine: String,
    action: ClipboardAction,
    text: Option<String>,
    paste: Option<bool>,
}

pub(super) async fn guest_clipboard<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GuestClipboardArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = ClipboardRequest {
        action: args.action,
        text: args.text,
        paste: args.paste,
    };
    Ok(CallToolResult::json(
        &client.guest_clipboard(m.id, &req).await?,
    ))
}
