//! Guest inspection, desktop interaction, and file-transfer MCP tool handlers.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    ClipboardAction, ClipboardRequest, ExecShellOption, GuestExecRequest, GuestPullFileRequest,
    GuestPushFileRequest, MouseAction, MouseRequest, SendKeysRequest, UiTreeRequest,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::polling::{
    DEFAULT_GUEST_WAIT_SECS, MAX_GUEST_WAIT_SECS, emit_progress, wait_for_guest_with_progress,
};
use super::{
    MachineOnlyArgs, decode_utf8_prefix, default_true, parse_args, resolve_target_machine,
};
use crate::McpConfig;
use crate::protocol::{CallToolResult, ContentBlock, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestWaitArgs {
    machine: String,
    timeout_secs: Option<u32>,
    #[serde(default)]
    wait_for_reboot: bool,
}

pub(super) async fn guest_wait<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: GuestWaitArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mut timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_GUEST_WAIT_SECS);
    if !(1..=MAX_GUEST_WAIT_SECS).contains(&timeout_secs) {
        return CallToolResult::error(format!(
            "timeout_secs must be between 1 and {MAX_GUEST_WAIT_SECS} (got {timeout_secs})."
        ));
    }
    if let Some(cap) = config.max_sync_wait_secs() {
        timeout_secs = timeout_secs.min(cap.clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32);
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match wait_for_guest_with_progress(
        client,
        m.id,
        &m.name,
        timeout_secs,
        args.wait_for_reboot,
        progress,
    )
    .await
    {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

fn default_shell_true() -> ExecShellOption {
    ExecShellOption::Bool(true)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestExecArgs {
    machine: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_shell_true")]
    shell: ExecShellOption,
    #[serde(default)]
    interactive: bool,
    #[serde(default)]
    wait_for_guest: bool,
    timeout_secs: Option<u32>,
}

pub(super) async fn guest_exec<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: GuestExecArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if args.wait_for_guest {
        let mut wait_secs = DEFAULT_GUEST_WAIT_SECS;
        if let Some(cap) = config.max_sync_wait_secs() {
            wait_secs = wait_secs.min(cap.clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32);
        }
        match wait_for_guest_with_progress(client, m.id, &m.name, wait_secs, false, progress).await
        {
            Ok(resp) if resp.ready => {}
            Ok(resp) => {
                return CallToolResult::error(format!(
                    "QEMU guest agent on '{}' did not become ready within {}ms.",
                    m.name, resp.elapsed_ms
                ));
            }
            Err(e) => return CallToolResult::from_client_error(&e),
        }
    }
    let req = GuestExecRequest {
        command: args.command,
        args: args.args,
        shell: args.shell,
        interactive: args.interactive,
        timeout_secs: args.timeout_secs,
    };
    match client.guest_exec(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreenshotRegionArgs {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestScreenshotArgs {
    machine: String,
    #[serde(default)]
    grid: bool,
    region: Option<ScreenshotRegionArgs>,
}

pub(super) async fn guest_screenshot<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestScreenshotArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let region = args.region.map(|r| (r.x, r.y, r.width, r.height));
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let png = match client.guest_screenshot(m.id, args.grid, region).await {
        Ok(b) => b,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let data = B64.encode(&png);
    let grid_note = if args.grid {
        " with full-screen coordinate grid"
    } else {
        ""
    };
    let summary = match (region, lab_core::mouse::png_dimensions(&png)) {
        (Some((rx, ry, rw, rh)), _) => format!(
            "Captured cropped PNG screenshot of '{}' (crop origin ({rx}, {ry}), {rw}x{rh} px{grid_note}, {} bytes). Pass full-screen pixel coordinates (matching the grid labels, starting at ({rx}, {ry})) to guest_mouse.",
            m.name,
            png.len()
        ),
        (None, Some((w, h))) => format!(
            "Captured PNG screenshot of '{}' ({w}x{h} px{grid_note}, {} bytes). Pass pixel coordinates in this {w}x{h} space to guest_mouse.",
            m.name,
            png.len()
        ),
        (None, None) => format!(
            "Captured PNG screenshot of '{}' ({} bytes).",
            m.name,
            png.len()
        ),
    };
    CallToolResult::blocks(vec![
        ContentBlock::Image {
            data,
            mime_type: "image/png".to_owned(),
        },
        ContentBlock::Text { text: summary },
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestPushFileArgs {
    machine: String,
    path: String,
    content: Option<String>,
    content_base64: Option<String>,
}

pub(super) async fn guest_push_file<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestPushFileArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let (content_base64, bytes_written) = match (args.content, args.content_base64) {
        (Some(text), None) => {
            let len = text.len();
            (B64.encode(text.as_bytes()), len)
        }
        (None, Some(b64)) => match B64.decode(&b64) {
            Ok(decoded) => (b64, decoded.len()),
            Err(e) => return CallToolResult::error(format!("Invalid content_base64: {e}")),
        },
        (Some(_), Some(_)) => {
            return CallToolResult::error(
                "Provide either 'content' or 'content_base64', not both.",
            );
        }
        (None, None) => {
            return CallToolResult::error(
                "Provide exactly one of 'content' (UTF-8 text) or 'content_base64'.",
            );
        }
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = GuestPushFileRequest {
        path: args.path.clone(),
        content_base64,
    };
    match client.guest_push_file(m.id, &req).await {
        Ok(()) => CallToolResult::json(&json!({
            "machine": m.name,
            "path": args.path,
            "bytes_written": bytes_written,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestPullFileArgs {
    machine: String,
    path: String,
    #[serde(default = "default_true")]
    as_text: bool,
    max_bytes: Option<u32>,
}

pub(super) async fn guest_pull_file<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestPullFileArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = GuestPullFileRequest {
        path: args.path.clone(),
        max_bytes: args.max_bytes,
    };
    let resp = match client.guest_pull_file(m.id, &req).await {
        Ok(r) => r,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if args.as_text
        && let Ok(bytes) = B64.decode(&resp.content_base64)
        && let Some(text) = decode_utf8_prefix(&bytes, resp.truncated)
    {
        return CallToolResult::json(&json!({
            "path": args.path,
            "size_bytes": resp.size_bytes,
            "truncated": resp.truncated,
            "encoding": "utf-8",
            "content": text,
        }));
    }
    CallToolResult::json(&json!({
        "path": args.path,
        "size_bytes": resp.size_bytes,
        "truncated": resp.truncated,
        "encoding": "base64",
        "content_base64": resp.content_base64,
    }))
}

pub(super) async fn guest_unlock<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MachineOnlyArgs = match parse_args(args) {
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
#[serde(deny_unknown_fields)]
struct GuestSendKeysArgs {
    machine: String,
    #[serde(default)]
    keys: Vec<String>,
    text: Option<String>,
    delay_ms: Option<u32>,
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
    if args.keys.is_empty() && args.text.as_deref().is_none_or(str::is_empty) {
        return CallToolResult::error("Provide at least one key in 'keys' or non-empty 'text'.");
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = SendKeysRequest {
        keys: args.keys,
        text: args.text,
        delay_ms: args.delay_ms,
        ..Default::default()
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
    x: u32,
    y: u32,
    to_x: Option<u32>,
    to_y: Option<u32>,
    scroll_delta: Option<i32>,
    screen_width: Option<u32>,
    screen_height: Option<u32>,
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
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = MouseRequest {
        action: args.action,
        x: args.x,
        y: args.y,
        to_x: args.to_x,
        to_y: args.to_y,
        scroll_delta: args.scroll_delta,
        screen_width: args.screen_width,
        screen_height: args.screen_height,
        ..Default::default()
    };
    match client.guest_mouse(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestUiTreeArgs {
    machine: String,
    window: Option<String>,
    max_depth: Option<u32>,
    max_elements: Option<u32>,
}

pub(super) async fn guest_ui_tree<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestUiTreeArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = UiTreeRequest {
        window: args.window,
        max_depth: args.max_depth,
        max_elements: args.max_elements,
        ..Default::default()
    };
    match client.guest_ui_tree(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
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
