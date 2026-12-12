//! Batched sequential macro (`guest_act`) MCP tool handler.

use lab_core::{GuestActRequest, GuestActStep, ScreenshotFormat, SettleOptions};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    parse_args, reject_unknown_keys, resolve_target_machine, validate_settle_options_value,
};
use crate::McpConfig;
use crate::protocol::{
    CallToolResult, ContentBlock, cua_recovery_guidance, extract_cua_code_from_message,
};
use crate::transport::{ApiClient, ApiTransport};

const MAX_ACT_STEPS: usize = 64;

fn validate_act_nested_fields(raw: &Value) -> Result<(), CallToolResult> {
    let Some(obj) = raw.as_object() else {
        return Ok(());
    };
    if let Some(settle) = obj.get("settle")
        && !settle.is_null()
    {
        validate_settle_options_value("settle", settle)?;
    }
    if let Some(steps) = obj.get("steps").and_then(Value::as_array) {
        for (idx, step) in steps.iter().enumerate() {
            let Some(step_obj) = step.as_object() else {
                continue;
            };
            let Some(action) = step_obj.get("action").and_then(Value::as_str) else {
                continue;
            };
            let allowed: &[&str] = match action {
                "click" | "double_click" | "triple_click" | "right_click" | "middle_click" => {
                    &["action", "x", "y", "target_ref", "epoch", "modifiers"]
                }
                "move" => &["action", "x", "y", "target_ref", "epoch"],
                "mouse_down" | "mouse_up" => &[
                    "action",
                    "x",
                    "y",
                    "target_ref",
                    "epoch",
                    "button",
                    "modifiers",
                ],
                "drag" => &["action", "x", "y", "to_x", "to_y", "modifiers"],
                "scroll" => &[
                    "action",
                    "x",
                    "y",
                    "target_ref",
                    "epoch",
                    "delta_y",
                    "delta_x",
                    "modifiers",
                ],
                "type" => &["action", "text", "delay_ms", "unicode_mode"],
                "key" => &["action", "keys", "delay_ms"],
                "hold_key" => &["action", "keys", "hold_ms"],
                "sleep" => &["action", "ms"],
                _ => continue,
            };
            reject_unknown_keys(
                &format!("steps[{idx}] (action='{action}')"),
                step_obj,
                allowed,
            )?;
        }
    }
    Ok(())
}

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
    if let Err(r) = validate_act_nested_fields(&args) {
        return r;
    }
    let args: GuestActArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.steps.is_empty() {
        return CallToolResult::error("guest_act requires at least one step in 'steps'.");
    }
    if args.steps.len() > MAX_ACT_STEPS {
        return CallToolResult::error(format!(
            "guest_act accepts at most {MAX_ACT_STEPS} steps (got {}).",
            args.steps.len()
        ));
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

    let is_error = resp.failed_step.is_some();
    let mut structured_map = serde_json::Map::new();
    structured_map.insert("steps_executed".into(), json!(resp.steps_executed));
    structured_map.insert("failed_step".into(), json!(resp.failed_step));
    structured_map.insert("error".into(), json!(resp.error));
    structured_map.insert("settle".into(), json!(resp.settle));
    structured_map.insert("screenshot_meta".into(), json!(resp.screenshot_meta));
    if is_error
        && let Some(err_msg) = resp.error.as_deref()
        && let Some(code) = extract_cua_code_from_message(err_msg)
        && let Some(recovery) = cua_recovery_guidance(409, code)
    {
        structured_map.insert("code".into(), Value::String(code.to_owned()));
        structured_map.insert("recoverable".into(), Value::Bool(true));
        structured_map.insert(
            "suggested_tool".into(),
            Value::String(recovery.suggested_tool.to_owned()),
        );
        structured_map.insert(
            "recovery".into(),
            Value::String(recovery.instruction.to_owned()),
        );
        structured_map.insert(
            "hint".into(),
            Value::String(recovery.instruction.to_owned()),
        );
    }
    let structured = Value::Object(structured_map);
    let summary_text = serde_json::to_string_pretty(&structured)
        .unwrap_or_else(|e| format!("{{\"serialization_error\": \"{e}\"}}"));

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
