//! Distributed compute node management and enrollment join-token subcommands (`labctl node ...`).

use lab_core::{
    CreateJoinTokenRequest, DrainNodeVmsAction, DrainNodeVmsRequest, ProviderKind,
    UpdateNodeRequest,
};
use serde_json::Value;
use uuid::Uuid;

use super::Context;
use crate::cli::args::{NodeCommand, NodeTokenCommand};
use crate::client::{ClientError, resolve_image};
use crate::render;

/// Parse a join-token TTL like `"15m"`, `"1h"`, or bare minutes `"30"` into minutes (`1..=10080`).
pub(crate) fn parse_ttl_minutes(raw: &str) -> Result<u32, ClientError> {
    let s = raw.trim().to_ascii_lowercase();
    let minutes = if let Some(h) = s.strip_suffix('h') {
        h.parse::<u32>().ok().and_then(|v| v.checked_mul(60))
    } else if let Some(m) = s.strip_suffix('m') {
        m.parse::<u32>().ok()
    } else {
        s.parse::<u32>().ok()
    };
    minutes
        .filter(|&m| (1..=10_080).contains(&m))
        .ok_or_else(|| {
            ClientError::local(
                format!("\"{raw}\" isn't a valid join-token TTL (use 1m..168h)"),
                Some("Examples: `--ttl 15m`, `--ttl 2h`, or `--ttl 30` (minutes)."),
            )
        })
}

fn parse_provider(raw: &str) -> Result<ProviderKind, ClientError> {
    match raw {
        "libvirt" => Ok(ProviderKind::Libvirt),
        "tart" => Ok(ProviderKind::Tart),
        other => Err(ClientError::local(
            format!("unknown provider \"{other}\""),
            Some("Use `libvirt` or `tart`."),
        )),
    }
}

pub(crate) async fn run(ctx: &mut Context<'_>, command: NodeCommand) -> Result<(), ClientError> {
    match command {
        NodeCommand::List => {
            let (ns, raw) = ctx.client.nodes().await?;
            ctx.emit(&raw, render::nodes(&ns));
        }
        NodeCommand::Inspect { id } => {
            let (n, raw) = ctx.client.node(&id).await?;
            ctx.emit(&raw, render::node_detail(&n));
        }
        NodeCommand::Drain { id } => {
            let req = UpdateNodeRequest {
                draining: Some(true),
                ..UpdateNodeRequest::default()
            };
            let (n, raw) = ctx.client.update_node(&id, &req).await?;
            ctx.emit(
                &raw,
                format!(
                    "Node {} ({}) is now draining (new placements blocked; existing VMs remain controllable).\n",
                    n.name, n.id
                ),
            );
        }
        NodeCommand::Undrain { id } => {
            let req = UpdateNodeRequest {
                draining: Some(false),
                ..UpdateNodeRequest::default()
            };
            let (n, raw) = ctx.client.update_node(&id, &req).await?;
            ctx.emit(
                &raw,
                format!(
                    "Node {} ({}) is accepting placements again.\n",
                    n.name, n.id
                ),
            );
        }
        NodeCommand::DrainVms { id, action, force } => {
            let action = match action.as_str() {
                "stop" => DrainNodeVmsAction::Stop,
                "hibernate" => DrainNodeVmsAction::Hibernate,
                other => {
                    return Err(ClientError::local(
                        format!("unknown drain-vms action \"{other}\""),
                        Some("Use `stop` or `hibernate`."),
                    ));
                }
            };
            let (resp, raw) = ctx
                .client
                .drain_node_vms(&id, &DrainNodeVmsRequest { action, force })
                .await?;
            ctx.emit(
                &raw,
                format!(
                    "Queued {} {} job(s) on node {} ({} skipped).\n",
                    resp.jobs.len(),
                    render::label(&resp.action),
                    resp.node_id,
                    resp.skipped_machine_ids.len()
                ),
            );
        }
        NodeCommand::Update {
            id,
            name,
            memory_reserve_mib,
            max_vms,
            schedulable,
            labels,
        } => {
            if name.is_none()
                && memory_reserve_mib.is_none()
                && max_vms.is_none()
                && schedulable.is_none()
                && labels.is_empty()
            {
                return Err(ClientError::local(
                    "specify at least one field to update",
                    Some("Use --name, --memory-reserve-mib, --max-vms, --schedulable, or --label."),
                ));
            }
            let req = UpdateNodeRequest {
                name,
                draining: None,
                schedulable,
                memory_reserve_mib,
                max_vms,
                labels: (!labels.is_empty()).then_some(labels),
            };
            let (n, raw) = ctx.client.update_node(&id, &req).await?;
            ctx.emit(&raw, render::node_detail(&n));
        }
        NodeCommand::Revoke { id } => {
            let (n, raw) = ctx.client.revoke_node(&id).await?;
            ctx.emit(
                &raw,
                format!(
                    "Revoked node {} ({}); active session dropped and credential invalidated.\n",
                    n.name, n.id
                ),
            );
        }
        NodeCommand::Remove { id, force } => {
            let raw = ctx.client.delete_node(&id, force).await?;
            let raw = if raw.is_null() {
                Value::Object(serde_json::Map::from_iter([
                    ("removed".into(), Value::Bool(true)),
                    ("id".into(), Value::String(id.clone())),
                ]))
            } else {
                raw
            };
            ctx.emit(&raw, format!("Removed node {id}.\n"));
        }
        NodeCommand::WarmCache { id, image } => {
            let (images, _) = ctx.client.images().await?;
            let img = resolve_image(&images, &image)?;
            let (resp, raw) = ctx.client.warm_node_cache(&id, img.id).await?;
            ctx.emit(
                &raw,
                format!(
                    "Cache warm for {} ({}) on node {}: {}.\n",
                    img.name,
                    render::short_id(&resp.image_id),
                    resp.node_id,
                    resp.status
                ),
            );
        }
        NodeCommand::Token { command } => run_token(ctx, command).await?,
    }
    Ok(())
}

async fn run_token(ctx: &mut Context<'_>, command: NodeTokenCommand) -> Result<(), ClientError> {
    match command {
        NodeTokenCommand::Create {
            name,
            provider,
            ttl,
        } => {
            let ttl_minutes = parse_ttl_minutes(&ttl)?;
            let expected_provider = provider.as_deref().map(parse_provider).transpose()?;
            let (resp, raw) = ctx
                .client
                .create_join_token(&CreateJoinTokenRequest {
                    suggested_name: name,
                    expected_provider,
                    ttl_minutes: Some(ttl_minutes),
                })
                .await?;
            ctx.emit(
                &raw,
                render::join_token_created(&resp, ctx.client.base_url()),
            );
        }
        NodeTokenCommand::List => {
            let (tokens, raw) = ctx.client.join_tokens().await?;
            ctx.emit(&raw, render::join_tokens(&tokens));
        }
        NodeTokenCommand::Revoke { id } => {
            let uuid = id.parse::<Uuid>().map_err(|_| {
                ClientError::local(
                    format!("\"{id}\" is not a valid join-token UUID"),
                    Some("Run `labctl node token list` to see token UUIDs."),
                )
            })?;
            let raw = ctx.client.delete_join_token(uuid).await?;
            let raw = if raw.is_null() {
                Value::Object(serde_json::Map::from_iter([
                    ("revoked".into(), Value::Bool(true)),
                    ("id".into(), Value::String(uuid.to_string())),
                ]))
            } else {
                raw
            };
            ctx.emit(&raw, format!("Revoked join token {uuid}.\n"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_parsing_supports_minutes_hours_and_bare_numbers() {
        assert_eq!(parse_ttl_minutes("15m").unwrap(), 15);
        assert_eq!(parse_ttl_minutes("2h").unwrap(), 120);
        assert_eq!(parse_ttl_minutes("45").unwrap(), 45);
        assert!(parse_ttl_minutes("0m").is_err());
        assert!(parse_ttl_minutes("200h").is_err());
        assert!(parse_ttl_minutes("nope").is_err());
    }
}
