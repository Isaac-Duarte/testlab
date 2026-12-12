//! Batched sequential macro (`guest_act`) MCP tool handler.

use lab_core::{GuestActRequest, GuestActStep, ScreenshotFormat, SettleOptions};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{parse_args, resolve_target_machine};
use crate::McpConfig;
use crate::protocol::{CallToolResult, ContentBlock};
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestActArgs {
    machine: String,
    steps: Vec<GuestActStep>,
    settle: Option<SettleOptions>,
    #[serde(default)]
    include_screenshot: bool,
    max_long_edge: Option<u32>,
    format: Option<ScreenshotFormat>,
    intent: Option<String>,
    screen_width: Option<u32>,
    screen_height: Option<u32>,
}

pub(super) async fn guest_act<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestActArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.steps.is_empty() {
        return CallToolResult::error("guest_act requires at least one step in 'steps'.");
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let mut settle = args.settle;
    if let Some(cap_secs) = config.max_sync_wait_secs() {
        let cap_ms = u32::try_from(cap_secs.saturating_mul(1000))
            .unwrap_or(u32::MAX)
            .max(100);
        let step_wait_ms: u32 = args.steps.iter().fold(0u32, |acc, step| {
            let extra = match step {
                GuestActStep::Sleep { ms } => *ms,
                GuestActStep::HoldKey { hold_ms, .. } => *hold_ms,
                _ => 0,
            };
            acc.saturating_add(extra)
        });
        if let Some(ref mut s) = settle {
            let remaining = cap_ms.saturating_sub(step_wait_ms).max(100);
            s.timeout_ms = Some(s.effective_timeout_ms().min(remaining));
        }
    }
    let req = GuestActRequest {
        steps: args.steps,
        settle,
        include_screenshot: args.include_screenshot,
        max_long_edge: args.max_long_edge,
        format: args.format,
        intent: args.intent,
        screen_width: args.screen_width,
        screen_height: args.screen_height,
    };
    let resp = match client.guest_act(m.id, &req).await {
        Ok(r) => r,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    let structured = json!({
        "steps_executed": resp.steps_executed,
        "failed_step": resp.failed_step,
        "error": resp.error,
        "settle": resp.settle,
        "screenshot_meta": resp.screenshot_meta,
    });
    let summary_text = serde_json::to_string_pretty(&structured)
        .unwrap_or_else(|e| format!("{{\"serialization_error\": \"{e}\"}}"));
    let is_error = resp.failed_step.is_some();

    let mut content = Vec::with_capacity(2);
    if let Some(b64) = resp.screenshot_base64 {
        let mime_type = resp
            .screenshot_meta
            .as_ref()
            .map_or("image/png", |meta| meta.format.content_type())
            .to_owned();
        content.push(ContentBlock::Image {
            data: b64,
            mime_type,
        });
    }
    content.push(ContentBlock::Text { text: summary_text });

    CallToolResult::blocks_with_structured(content, structured, is_error)
}
