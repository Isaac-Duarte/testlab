//! Network condition commands (`labctl net` and `labctl net-conditions`) and condition parsing.

use serde_json::Value;

use super::Context;
use crate::client::ClientError;
use crate::render;

/// Parsed arguments for `labctl net`.
pub(crate) struct NetArgs {
    pub machine: String,
    pub condition: Option<String>,
    pub group: Option<String>,
    pub delay: Option<u32>,
    pub jitter: Option<u32>,
    pub loss: Option<f32>,
    pub rate: Option<u32>,
}

/// Parse a CLI network condition (`normal`, `offline`, `isolated`, `slow`, or a preset id)
/// and validate that `--group` and custom shaping flags match the selected mode.
pub fn parse_condition(
    word: &str,
    group: Option<String>,
    shaping: Option<lab_core::NetShaping>,
) -> Result<lab_core::NetworkCondition, ClientError> {
    use lab_core::{NetworkCondition, NetworkMode};
    let w = word.trim().to_ascii_lowercase().replace('-', "_");
    let mut c = match w.as_str() {
        "normal" => NetworkCondition::of(NetworkMode::Normal),
        "offline" => NetworkCondition::of(NetworkMode::Offline),
        "isolated" => NetworkCondition::of(NetworkMode::Isolated),
        "slow" | "custom" => NetworkCondition::of(NetworkMode::Slow),
        id => NetworkCondition {
            preset: Some(id.to_owned()),
            ..NetworkCondition::of(NetworkMode::Slow)
        },
    };
    if group.is_some() && c.mode != NetworkMode::Isolated {
        return Err(ClientError::local(
            "--group only goes with isolated",
            Some("Use `labctl net MACHINE isolated --group NAME`."),
        ));
    }
    if shaping.is_some() && c.mode != NetworkMode::Slow {
        return Err(ClientError::local(
            "--delay, --jitter, --loss and --rate only go with slow",
            Some("Use `labctl net MACHINE slow --delay 200 --loss 2`."),
        ));
    }
    c.group = group;
    if c.mode == NetworkMode::Slow && c.preset.is_none() {
        c.shaping = Some(shaping.ok_or_else(|| {
            ClientError::local(
                "slow needs a preset or custom values",
                Some("Name a preset (`labctl net-conditions`), or add --delay, --loss or --rate."),
            )
        })?);
    } else if shaping.is_some() {
        return Err(ClientError::local(
            "a preset has its own values",
            Some("Use `slow --delay ...` for custom values."),
        ));
    }
    Ok(c)
}

pub(crate) async fn net(ctx: &mut Context<'_>, args: NetArgs) -> Result<(), ClientError> {
    let NetArgs {
        machine,
        condition,
        group,
        delay,
        jitter,
        loss,
        rate,
    } = args;
    let m = ctx.client.resolve(&machine).await?;
    let Some(word) = condition else {
        let (m, raw) = ctx.client.machine(m.id).await?;
        ctx.emit(&raw, render::network(&m));
        return Ok(());
    };
    let custom =
        (delay.is_some() || jitter.is_some() || loss.is_some() || rate.is_some()).then(|| {
            lab_core::NetShaping {
                delay_ms: delay.unwrap_or(0),
                jitter_ms: jitter.unwrap_or(0),
                loss_pct: loss.unwrap_or(0.0),
                rate_kbit: rate,
            }
        });
    let c = parse_condition(&word, group, custom)?;
    let (m, raw): (lab_core::Machine, Value) = ctx
        .client
        .put(
            &format!("/api/machines/{}/network", m.id),
            serde_json::to_value(&c).unwrap_or_default(),
        )
        .await?;
    ctx.emit(&raw, render::network(&m));
    Ok(())
}

pub(crate) async fn net_conditions(ctx: &mut Context<'_>) -> Result<(), ClientError> {
    let (o, raw): (lab_core::NetworkOptions, Value) =
        ctx.client.get("/api/network-conditions").await?;
    ctx.emit(&raw, render::network_options(&o));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn net_conditions_parse() {
        use lab_core::NetworkMode;
        assert_eq!(
            parse_condition("offline", None, None).unwrap().mode,
            NetworkMode::Offline
        );
        let c = parse_condition("slow-wan", None, None).unwrap();
        assert_eq!(
            (c.mode, c.preset.as_deref()),
            (NetworkMode::Slow, Some("slow_wan"))
        );
        let s = lab_core::NetShaping {
            delay_ms: 200,
            jitter_ms: 0,
            loss_pct: 2.0,
            rate_kbit: None,
        };
        let c = parse_condition("slow", None, Some(s.clone())).unwrap();
        assert_eq!(c.shaping, Some(s.clone()));
        let c = parse_condition("isolated", Some("lab1".into()), None).unwrap();
        assert_eq!(c.group.as_deref(), Some("lab1"));
        assert!(parse_condition("slow", None, None).is_err());
        assert!(parse_condition("offline", Some("g".into()), None).is_err());
        assert!(parse_condition("offline", None, Some(s.clone())).is_err());
        assert!(parse_condition("lossy", None, Some(s)).is_err());
    }
}
