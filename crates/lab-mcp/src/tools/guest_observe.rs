//! Guest observation, exec, file transfer, UI tree, window focus, condition-wait, and trajectory
//! MCP tool handlers.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    ExecShellOption, FocusWindowRequest, GuestExecRequest, GuestPullFileRequest,
    GuestPushFileRequest, GuestWaitCondition, GuestWaitForRequest, ScreenshotFormat,
    ScreenshotMeta, UiTreeFormat, UiTreeRequest,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::polling::{DEFAULT_GUEST_WAIT_SECS, MAX_GUEST_WAIT_SECS, wait_for_guest_with_progress};
use super::{
    ToolErr, ToolResult, decode_utf8_prefix, default_true, parse_args, parse_uuid,
    reject_unknown_keys, resolve_target_machine, validate_settle_options_value,
};
use crate::McpConfig;
use crate::error::ClientError;
use crate::protocol::{CallToolResult, ContentBlock, ProgressSink};
use crate::transport::{ApiClient, ApiTransport, BinaryResponse};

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
) -> ToolResult {
    let args: GuestWaitArgs = parse_args(args)?;
    let mut timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_GUEST_WAIT_SECS);
    if !(1..=MAX_GUEST_WAIT_SECS).contains(&timeout_secs) {
        return Err(ToolErr::msg(format!(
            "timeout_secs must be between 1 and {MAX_GUEST_WAIT_SECS} (got {timeout_secs})."
        )));
    }
    if let Some(cap) = config.max_sync_wait_secs() {
        timeout_secs = timeout_secs.min(cap.clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32);
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let resp = wait_for_guest_with_progress(
        client,
        m.id,
        &m.name,
        timeout_secs,
        args.wait_for_reboot,
        progress,
    )
    .await?;
    Ok(CallToolResult::json(&resp))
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
) -> ToolResult {
    let args: GuestExecArgs = parse_args(args)?;
    if let Some(t) = args.timeout_secs
        && !(1..=MAX_GUEST_WAIT_SECS).contains(&t)
    {
        return Err(ToolErr::msg(format!(
            "timeout_secs must be between 1 and {MAX_GUEST_WAIT_SECS} (got {t})."
        )));
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let started = tokio::time::Instant::now();
    let cap_secs = config
        .max_sync_wait_secs()
        .map(|cap| cap.clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32);
    if args.wait_for_guest {
        let wait_secs =
            cap_secs.map_or(DEFAULT_GUEST_WAIT_SECS, |c| DEFAULT_GUEST_WAIT_SECS.min(c));
        let resp =
            wait_for_guest_with_progress(client, m.id, &m.name, wait_secs, false, progress).await?;
        if !resp.ready {
            return Err(ToolErr::msg(format!(
                "QEMU guest agent on '{}' did not become ready within {}ms.",
                m.name, resp.elapsed_ms
            )));
        }
    }
    let mut exec_timeout_secs = args.timeout_secs;
    if let Some(cap) = cap_secs {
        let elapsed = u32::try_from(started.elapsed().as_secs()).unwrap_or(u32::MAX);
        let remaining = cap.saturating_sub(elapsed).max(1);
        exec_timeout_secs = Some(exec_timeout_secs.unwrap_or(60).min(remaining));
    }
    let req = GuestExecRequest {
        command: args.command,
        args: args.args,
        shell: args.shell,
        interactive: args.interactive,
        timeout_secs: exec_timeout_secs,
    };
    Ok(CallToolResult::json(&client.guest_exec(m.id, &req).await?))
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
    max_long_edge: Option<u32>,
    format: Option<ScreenshotFormat>,
}

fn parse_u32_header(resp: &BinaryResponse, name: &str) -> Option<u32> {
    resp.header(name)?.trim().parse::<u32>().ok()
}

fn parse_f32_header(resp: &BinaryResponse, name: &str) -> Option<f32> {
    resp.header(name)?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn build_screenshot_meta(
    resp: &BinaryResponse,
    region: Option<(u32, u32, u32, u32)>,
    requested_format: Option<ScreenshotFormat>,
) -> ScreenshotMeta {
    let format = resp
        .header("content-type")
        .and_then(|ct| {
            let lower = ct.to_ascii_lowercase();
            if lower.contains("image/webp") {
                Some(ScreenshotFormat::Webp)
            } else if lower.contains("image/png") {
                Some(ScreenshotFormat::Png)
            } else {
                None
            }
        })
        .or(requested_format)
        .unwrap_or(ScreenshotFormat::Png);

    let png_dims = lab_core::mouse::png_dimensions(&resp.bytes);
    let width = parse_u32_header(resp, "x-image-width")
        .or_else(|| png_dims.map(|(w, _)| w))
        .or_else(|| region.map(|(_, _, rw, _)| rw))
        .unwrap_or(0);
    let height = parse_u32_header(resp, "x-image-height")
        .or_else(|| png_dims.map(|(_, h)| h))
        .or_else(|| region.map(|(_, _, _, rh)| rh))
        .unwrap_or(0);
    let full_width = parse_u32_header(resp, "x-full-width").unwrap_or(width);
    let full_height = parse_u32_header(resp, "x-full-height").unwrap_or(height);

    ScreenshotMeta {
        width,
        height,
        full_width,
        full_height,
        logical_width: parse_u32_header(resp, "x-logical-width").unwrap_or(full_width),
        logical_height: parse_u32_header(resp, "x-logical-height").unwrap_or(full_height),
        scale_factor: parse_f32_header(resp, "x-scale-factor").unwrap_or(1.0),
        crop_x: parse_u32_header(resp, "x-crop-x").unwrap_or_else(|| region.map_or(0, |r| r.0)),
        crop_y: parse_u32_header(resp, "x-crop-y").unwrap_or_else(|| region.map_or(0, |r| r.1)),
        format,
    }
}

pub(super) async fn guest_screenshot<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GuestScreenshotArgs = parse_args(args)?;
    let region = args.region.map(|r| (r.x, r.y, r.width, r.height));
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let bin = client
        .guest_screenshot_with_options(m.id, args.grid, region, args.max_long_edge, args.format)
        .await?;
    let meta = build_screenshot_meta(&bin, region, args.format);
    let data = B64.encode(&bin.bytes);
    let format_label = match meta.format {
        ScreenshotFormat::Png => "PNG",
        ScreenshotFormat::Webp => "WebP",
    };
    let grid_note = if args.grid {
        " with full-screen coordinate grid"
    } else {
        ""
    };
    let summary = if let Some((rx, ry, rw, rh)) = region {
        format!(
            "Captured cropped {format_label} screenshot of '{}' (crop origin ({rx}, {ry}), {rw}x{rh} px{grid_note}, image {}x{}, full {}x{}, {} bytes). Pass full-screen pixel coordinates (matching the grid labels, starting at ({rx}, {ry})) to guest_mouse or guest_act.",
            m.name,
            meta.width,
            meta.height,
            meta.full_width,
            meta.full_height,
            bin.bytes.len()
        )
    } else if meta.width > 0 && meta.height > 0 {
        format!(
            "Captured {format_label} screenshot of '{}' ({}x{} px, full {}x{}, logical {}x{}, scale {:.2}{grid_note}, {} bytes). Pass full-screen coordinates in {}x{} space to guest_mouse or guest_act.",
            m.name,
            meta.width,
            meta.height,
            meta.full_width,
            meta.full_height,
            meta.logical_width,
            meta.logical_height,
            meta.scale_factor,
            bin.bytes.len(),
            meta.full_width,
            meta.full_height,
        )
    } else {
        format!(
            "Captured {format_label} screenshot of '{}' ({} bytes).",
            m.name,
            bin.bytes.len()
        )
    };
    let structured = serde_json::to_value(&meta).unwrap_or_else(|_| json!({}));
    Ok(CallToolResult::blocks_with_structured(
        vec![
            ContentBlock::Image {
                data,
                mime_type: meta.format.content_type().to_owned(),
            },
            ContentBlock::Text { text: summary },
        ],
        structured,
        false,
    ))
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
) -> ToolResult {
    let args: GuestPushFileArgs = parse_args(args)?;
    let (content_base64, bytes_written) = match (args.content, args.content_base64) {
        (Some(text), None) => {
            let len = text.len();
            (B64.encode(text.as_bytes()), len)
        }
        (None, Some(b64)) => {
            let decoded = B64
                .decode(&b64)
                .map_err(|e| ToolErr::msg(format!("Invalid content_base64: {e}")))?;
            (b64, decoded.len())
        }
        (Some(_), Some(_)) => {
            return Err(ToolErr::msg(
                "Provide either 'content' or 'content_base64', not both.",
            ));
        }
        (None, None) => {
            return Err(ToolErr::msg(
                "Provide exactly one of 'content' (UTF-8 text) or 'content_base64'.",
            ));
        }
    };
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = GuestPushFileRequest {
        path: args.path.clone(),
        content_base64,
    };
    client.guest_push_file(m.id, &req).await?;
    Ok(CallToolResult::json(&json!({
        "machine": m.name,
        "path": args.path,
        "bytes_written": bytes_written,
    })))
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
) -> ToolResult {
    let args: GuestPullFileArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = GuestPullFileRequest {
        path: args.path.clone(),
        max_bytes: args.max_bytes,
    };
    let resp = client.guest_pull_file(m.id, &req).await?;
    if args.as_text
        && let Ok(bytes) = B64.decode(&resp.content_base64)
        && let Some(text) = decode_utf8_prefix(&bytes, resp.truncated)
    {
        return Ok(CallToolResult::json(&json!({
            "path": args.path,
            "size_bytes": resp.size_bytes,
            "truncated": resp.truncated,
            "encoding": "utf-8",
            "content": text,
        })));
    }
    Ok(CallToolResult::json(&json!({
        "path": args.path,
        "size_bytes": resp.size_bytes,
        "truncated": resp.truncated,
        "encoding": "base64",
        "content_base64": resp.content_base64,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestUiTreeArgs {
    machine: String,
    #[serde(default = "default_ui_tree_yaml")]
    format: UiTreeFormat,
    window: Option<String>,
    max_depth: Option<u32>,
    max_elements: Option<u32>,
}

const fn default_ui_tree_yaml() -> UiTreeFormat {
    UiTreeFormat::Yaml
}

pub(super) async fn guest_ui_tree<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GuestUiTreeArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = UiTreeRequest {
        format: Some(args.format),
        window: args.window,
        max_depth: args.max_depth,
        max_elements: args.max_elements,
    };
    let resp = client.guest_ui_tree(m.id, &req).await?;
    let structured = json!({
        "epoch": resp.epoch,
        "windows": resp.windows,
        "elements": resp.elements,
        "truncated": resp.truncated,
    });
    let text = match resp.yaml {
        Some(yaml) if args.format == UiTreeFormat::Yaml => yaml,
        _ => serde_json::to_string_pretty(&structured)
            .unwrap_or_else(|e| format!("{{\"serialization_error\": \"{e}\"}}")),
    };
    Ok(CallToolResult::blocks_with_structured(
        vec![ContentBlock::Text { text }],
        structured,
        false,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestFocusWindowArgs {
    machine: String,
    title: Option<String>,
    process_name: Option<String>,
    intent: Option<String>,
}

pub(super) async fn guest_focus_window<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GuestFocusWindowArgs = parse_args(args)?;
    if args.title.as_deref().is_none_or(|s| s.trim().is_empty())
        && args
            .process_name
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(ToolErr::msg(
            "Provide at least one of 'title' or 'process_name' to match a window.",
        ));
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = FocusWindowRequest {
        title: args.title,
        process_name: args.process_name,
        intent: args.intent,
    };
    match client.guest_focus_window(m.id, &req).await? {
        Value::Null => Ok(CallToolResult::json_structured(
            &json!({ "machine": m.name, "focused": true }),
        )),
        resp => Ok(CallToolResult::json_structured(&resp)),
    }
}

fn validate_wait_condition_fields(raw: &Value) -> Result<(), ToolErr> {
    let Some(cond) = raw.get("condition").and_then(Value::as_object) else {
        return Ok(());
    };
    let Some(kind) = cond.get("kind").and_then(Value::as_str) else {
        return Ok(());
    };
    let allowed: &[&str] = match kind {
        "screen_change" => &["kind", "threshold"],
        "screen_settle" => &["kind", "settle"],
        "ui_element" => &["kind", "name", "control_type", "window"],
        "window" => &["kind", "title"],
        "port" => &["kind", "port", "host"],
        "process" => &["kind", "name"],
        _ => return Ok(()),
    };
    reject_unknown_keys(&format!("condition (kind='{kind}')"), cond, allowed)?;
    if kind == "screen_settle"
        && let Some(settle) = cond.get("settle")
        && !settle.is_null()
    {
        validate_settle_options_value("condition.settle", settle)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestWaitForArgs {
    machine: String,
    condition: GuestWaitCondition,
    timeout_ms: Option<u32>,
    poll_ms: Option<u32>,
    intent: Option<String>,
}

pub(super) async fn guest_wait_for<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    validate_wait_condition_fields(&args)?;
    let args: GuestWaitForArgs = parse_args(args)?;
    if let GuestWaitCondition::UiElement {
        ref name,
        ref control_type,
        ref window,
    } = args.condition
        && name.as_deref().is_none_or(|s| s.trim().is_empty())
        && control_type.as_deref().is_none_or(|s| s.trim().is_empty())
        && window.as_deref().is_none_or(|s| s.trim().is_empty())
    {
        return Err(ToolErr::msg(
            "condition (kind='ui_element') requires at least one non-empty filter: 'name', 'control_type', or 'window'.",
        ));
    }
    let mut timeout_ms = args.timeout_ms;
    if let Some(cap_secs) = config.max_sync_wait_secs() {
        let cap_ms = u32::try_from(cap_secs.saturating_mul(1000)).unwrap_or(u32::MAX);
        timeout_ms = Some(timeout_ms.unwrap_or(15_000).min(cap_ms.max(1_000)));
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = GuestWaitForRequest {
        condition: args.condition,
        timeout_ms,
        poll_ms: args.poll_ms,
        intent: args.intent,
    };
    Ok(CallToolResult::json_structured(
        &client.guest_wait_for(m.id, &req).await?,
    ))
}

async fn enforce_recording_access<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    recording_id: Uuid,
) -> Result<(), ToolErr> {
    let machines = client.machines(true).await?;
    for machine in machines {
        if machine.imported
            || config
                .prefix()
                .is_some_and(|p| !machine.name.starts_with(p))
        {
            continue;
        }
        match client.recordings(machine.id).await {
            Ok(recs) if recs.iter().any(|r| r.id == recording_id) => return Ok(()),
            Ok(_)
            | Err(ClientError::Api {
                status: 403 | 404, ..
            }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let msg = match config.prefix() {
        Some(prefix) => format!(
            "Refused: recording '{recording_id}' does not belong to an accessible non-imported '{prefix}*' machine."
        ),
        None => format!(
            "Refused: recording '{recording_id}' does not belong to an accessible non-imported machine."
        ),
    };
    Err(ToolErr::msg(msg))
}

const MAX_TRAJECTORY_LIMIT: u32 = 2000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetTrajectoryArgs {
    machine: Option<String>,
    recording_id: Option<String>,
    limit: Option<u32>,
}

pub(super) async fn get_trajectory<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GetTrajectoryArgs = parse_args(args)?;
    if let Some(limit) = args.limit
        && !(1..=MAX_TRAJECTORY_LIMIT).contains(&limit)
    {
        return Err(ToolErr::msg(format!(
            "limit must be between 1 and {MAX_TRAJECTORY_LIMIT} (got {limit})."
        )));
    }
    let mut events = match (args.machine, args.recording_id) {
        (Some(machine_query), None) => {
            let m = resolve_target_machine(client, config, &machine_query).await?;
            client.machine_trajectory(m.id, args.limit).await?
        }
        (None, Some(rec_raw)) => {
            let rec_id = parse_uuid(&rec_raw, "recording_id")?;
            enforce_recording_access(client, config, rec_id).await?;
            client.recording_trajectory(rec_id, args.limit).await?
        }
        (Some(_), Some(_)) => {
            return Err(ToolErr::msg(
                "Specify either 'machine' or 'recording_id', not both.",
            ));
        }
        (None, None) => {
            return Err(ToolErr::msg("Specify one of 'machine' or 'recording_id'."));
        }
    };
    let total = events.len();
    if let Some(limit) = args.limit
        && events.len() > limit as usize
    {
        events.drain(..events.len() - limit as usize);
    }
    Ok(CallToolResult::json_structured(&json!({
        "count": events.len(),
        "total": total,
        "events": events,
    })))
}
