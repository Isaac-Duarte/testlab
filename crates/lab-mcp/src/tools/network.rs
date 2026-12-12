//! Network condition MCP tool handlers.

use lab_core::{NetShaping, NetworkCondition, NetworkMode};
use serde::Deserialize;
use serde_json::Value;

use super::{EmptyArgs, parse_args, resolve_target_machine};
use crate::McpConfig;
use crate::helpers::parse_condition;
use crate::protocol::CallToolResult;
use crate::transport::{ApiClient, ApiTransport};

pub(super) fn parse_network_condition_value(v: Value) -> Result<NetworkCondition, CallToolResult> {
    match v {
        Value::String(s) => {
            parse_condition(&s, None, None).map_err(|e| CallToolResult::from_client_error(&e))
        }
        other @ Value::Object(_) => {
            if let Some(obj) = other.as_object()
                && obj.get("mode").and_then(Value::as_str) == Some("slow")
                && obj.get("preset").is_some_and(|p| !p.is_null())
                && obj.get("shaping").is_some_and(|s| !s.is_null())
            {
                return Err(CallToolResult::error(
                    "Specify either 'preset' or custom shaping parameters, not both.",
                ));
            }
            let cond: NetworkCondition = serde_json::from_value(other).map_err(|e| {
                CallToolResult::error(format!("Invalid network_condition object: {e}"))
            })?;
            if cond.mode == NetworkMode::Slow && cond.preset.is_some() && cond.shaping.is_some() {
                return Err(CallToolResult::error(
                    "Specify either 'preset' or custom shaping parameters, not both.",
                ));
            }
            Ok(cond)
        }
        _ => Err(CallToolResult::error(
            "network_condition must be a mode/preset string or a NetworkCondition object.",
        )),
    }
}

pub(super) async fn get_network_options<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.network_options().await {
        Ok(opts) => CallToolResult::json(&opts),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetNetworkConditionArgs {
    machine: String,
    mode: NetworkMode,
    group: Option<String>,
    preset: Option<String>,
    latency_ms: Option<u32>,
    jitter_ms: Option<u32>,
    loss_pct: Option<f32>,
    rate_kbit: Option<u32>,
}

pub(super) async fn set_network_condition<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: SetNetworkConditionArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };

    let has_shaping = args.latency_ms.is_some()
        || args.jitter_ms.is_some()
        || args.loss_pct.is_some()
        || args.rate_kbit.is_some();

    if args.group.is_some() && args.mode != NetworkMode::Isolated {
        return CallToolResult::error("'group' is only valid when mode is 'isolated'.");
    }
    if (args.preset.is_some() || has_shaping) && args.mode != NetworkMode::Slow {
        return CallToolResult::error(
            "'preset' and shaping parameters (latency_ms, jitter_ms, loss_pct, rate_kbit) are only valid when mode is 'slow'.",
        );
    }
    if args.mode == NetworkMode::Slow {
        if args.preset.is_some() && has_shaping {
            return CallToolResult::error(
                "Specify either 'preset' or custom shaping parameters, not both.",
            );
        }
        if args.preset.is_none() && !has_shaping {
            return CallToolResult::error(
                "mode='slow' requires either 'preset' (see get_network_options) or at least one of latency_ms, jitter_ms, loss_pct, rate_kbit.",
            );
        }
    }

    let shaping = has_shaping.then(|| NetShaping {
        delay_ms: args.latency_ms.unwrap_or(0),
        jitter_ms: args.jitter_ms.unwrap_or(0),
        loss_pct: args.loss_pct.unwrap_or(0.0),
        rate_kbit: args.rate_kbit,
    });

    let cond = NetworkCondition {
        mode: args.mode,
        group: args.group,
        preset: args.preset,
        shaping,
    };

    match client.set_network(m.id, &cond).await {
        Ok(machine) => CallToolResult::json(&machine),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::parse_network_condition_value;
    use crate::protocol::ContentBlock;

    #[test]
    fn parse_network_condition_rejects_preset_and_shaping_together() {
        for payload in [
            json!({
                "mode": "slow",
                "preset": "slow_wan",
                "shaping": { "delay_ms": 100 }
            }),
            json!({
                "mode": "slow",
                "preset": "slow_wan",
                "shaping": { "rate_kbit": 1000 }
            }),
        ] {
            let err = parse_network_condition_value(payload).unwrap_err();
            assert!(err.is_error);
            let ContentBlock::Text { text } = &err.content[0] else {
                panic!("expected text error");
            };
            assert!(
                text.contains("Specify either 'preset' or custom shaping parameters, not both."),
                "{text}"
            );
        }

        // Preset-only and custom-shaping-only objects remain valid.
        let preset_only = parse_network_condition_value(json!({
            "mode": "slow",
            "preset": "slow_wan"
        }))
        .expect("preset-only object must parse");
        assert_eq!(preset_only.preset.as_deref(), Some("slow_wan"));
        assert!(preset_only.shaping.is_none());

        let shaping_only = parse_network_condition_value(json!({
            "mode": "slow",
            "shaping": { "delay_ms": 100 }
        }))
        .expect("shaping-only object must parse");
        assert!(shaping_only.preset.is_none());
        assert_eq!(shaping_only.shaping.unwrap().delay_ms, 100);
    }
}
