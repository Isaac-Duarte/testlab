//! Read-only distributed compute node inspection subcommands (`labctl node list|inspect|metrics|updates`).

use super::Context;
use crate::cli::args::NodeCommand;
use crate::client::ClientError;
use crate::render;

pub(crate) async fn run(ctx: &mut Context<'_>, command: NodeCommand) -> Result<(), ClientError> {
    match command {
        NodeCommand::List => {
            let ns = ctx.client.api().nodes().await?;
            ctx.emit(&ns, render::nodes(&ns));
        }
        NodeCommand::Inspect { id } => {
            let (n, raw) = ctx.client.node(&id).await?;
            ctx.emit(&raw, render::node_detail(&n));
        }
        NodeCommand::Metrics { id, limit } => {
            let (history, raw) = ctx.client.node_metrics(&id, limit).await?;
            ctx.emit(&raw, render::node_metrics(&history));
        }
        NodeCommand::Updates => {
            let (overview, raw) = ctx.client.node_update_overview().await?;
            ctx.emit(&raw, render::node_updates(&overview));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::get};
    use clap::Parser as _;
    use lab_core::{
        NodeReleaseAsset, NodeRolloutState, NodeRolloutStatus, NodeRolloutTrigger,
        NodeUpdateDrainMode, NodeUpdateOverview, NodeUpdatePolicy, NodeUpdatePolicyMode,
        NodeUpdateRecord, NodeUpdateState, NodeUpdateTrigger,
    };
    use time::OffsetDateTime;
    use uuid::Uuid;

    use crate::cli::{Cli, run_non_interactive};

    #[tokio::test]
    async fn node_updates_renders_text_and_json() {
        let rollout_id = Uuid::new_v4();
        let update_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let overview = NodeUpdateOverview {
            controller_version: "0.4.0".into(),
            policy: NodeUpdatePolicy {
                mode: NodeUpdatePolicyMode::Manual,
                drain_mode: NodeUpdateDrainMode::Auto,
                maintenance_window: None,
                max_concurrent: 2,
                pause_on_failure: true,
                auto_cordon: true,
                drain_timeout_secs: 900,
            },
            rollout: Some(NodeRolloutStatus {
                id: rollout_id,
                state: NodeRolloutState::Running,
                trigger: NodeRolloutTrigger::Manual,
                target_version: "0.4.0".into(),
                drain_mode: NodeUpdateDrainMode::Auto,
                max_concurrent: 2,
                pause_on_failure: true,
                node_ids: vec!["kvm-1".into(), "mac-1".into()],
                completed_node_ids: vec!["kvm-1".into()],
                skipped_node_ids: vec![],
                failed_node_id: None,
                pause_reason: None,
                last_error: None,
                created_by: None,
                created_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: None,
            }),
            recent_updates: vec![NodeUpdateRecord {
                id: update_id,
                node_id: "kvm-1".into(),
                rollout_id: Some(rollout_id),
                job_id: Some(job_id),
                trigger: NodeUpdateTrigger::Rollout,
                state: NodeUpdateState::Succeeded,
                from_version: Some("0.3.2".into()),
                to_version: "0.4.0".into(),
                drain_mode: NodeUpdateDrainMode::Quiesce,
                error: None,
                started_at: OffsetDateTime::UNIX_EPOCH,
                updated_at: OffsetDateTime::UNIX_EPOCH,
                finished_at: Some(OffsetDateTime::UNIX_EPOCH),
            }],
            hosted_releases: vec![NodeReleaseAsset {
                version: "0.4.0".into(),
                target_triple: "x86_64-unknown-linux-gnu".into(),
                filename: "lab-node-v0.4.0-x86_64-unknown-linux-gnu".into(),
                sha256: "0123456789abcdef0123456789abcdef".into(),
                size_bytes: 18 * 1024 * 1024,
                uploaded_at: OffsetDateTime::UNIX_EPOCH,
            }],
        };
        let app = Router::new().route(
            "/api/nodes/update-policy",
            get(move || {
                let overview = overview.clone();
                async move { Json(overview) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let url = format!("http://{addr}");
        let cli = Cli::try_parse_from(["labctl", "--url", &url, "node", "updates"]).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_non_interactive(cli, &mut out, &mut err).await;
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Controller version: 0.4.0"), "{text}");
        assert!(text.contains("Rollout:"), "{text}");
        assert!(text.contains("1/2 completed (0 skipped)"), "{text}");
        assert!(text.contains("Hosted releases:"), "{text}");
        assert!(text.contains("x86_64-unknown-linux-gnu"), "{text}");
        assert!(text.contains("Recent updates:"), "{text}");
        assert!(text.contains("0.3.2 -> 0.4.0"), "{text}");

        let cli_json =
            Cli::try_parse_from(["labctl", "--url", &url, "--json", "node", "updates"]).unwrap();
        let (mut out_j, mut err_j) = (Vec::new(), Vec::new());
        let code_j = run_non_interactive(cli_json, &mut out_j, &mut err_j).await;
        assert_eq!(code_j, 0, "stderr: {}", String::from_utf8_lossy(&err_j));
        let parsed: serde_json::Value = serde_json::from_slice(&out_j).unwrap();
        assert_eq!(parsed["controller_version"], "0.4.0");
        assert_eq!(parsed["hosted_releases"][0]["version"], "0.4.0");

        srv.abort();
    }
}
