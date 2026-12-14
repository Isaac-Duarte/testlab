//! Snapshot and custom base-image MCP tool handlers.

use std::time::Duration;

use lab_core::{ImageKind, JobState, MakeImageMode, MakeImageRequest};
use serde::Deserialize;
use serde_json::{Value, json};

use super::polling::{finish_machine_job, poll_job};
use super::{
    DEFAULT_WAIT_SECS, MachineOnlyArgs, ToolErr, ToolResult, default_true, parse_args,
    resolve_target_machine, trim_opt, wait_timeout,
};
use crate::McpConfig;
use crate::helpers::resolve_image_by_kind;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const DEFAULT_MAKE_IMAGE_WAIT_SECS: u64 = 1800;

pub(super) async fn list_snapshots<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let snaps = client.snapshots(m.id).await?;
    Ok(CallToolResult::json(&json!({
        "machine": m.name,
        "machine_id": m.id,
        "snapshots": snaps,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSnapshotArgs {
    machine: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn create_snapshot<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: CreateSnapshotArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let job = client.snapshot(m.id, &args.name, &args.description).await?;
    Ok(finish_machine_job(client, m.id, job, args.wait, timeout, false, progress).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevertSnapshotArgs {
    machine: String,
    snapshot: String,
    keep_current_as: Option<String>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn revert_snapshot<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: RevertSnapshotArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let deadline = tokio::time::Instant::now() + timeout;

    let mut saved_snapshot: Option<Value> = None;
    if let Some(keep_name) = trim_opt(args.keep_current_as.as_deref()) {
        let snap_job = client
            .snapshot(
                m.id,
                &keep_name,
                &format!("Saved before reverting to '{}'", args.snapshot),
            )
            .await?;
        let remaining = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_secs(1));
        let (job, logs) = poll_job(client, snap_job.id, remaining, progress).await?;
        if job.state != JobState::Succeeded {
            return Ok(CallToolResult::json_with_error(
                &json!({
                    "error": format!("Failed to save current state as '{keep_name}'; revert aborted."),
                    "job": job,
                    "logs": logs,
                }),
                true,
            ));
        }
        saved_snapshot = Some(json!({ "name": keep_name, "job": job, "logs": logs }));
    }

    let job = client.revert(m.id, &args.snapshot).await?;
    if !args.wait {
        return Ok(CallToolResult::json(
            &json!({ "saved_snapshot": saved_snapshot, "job": job }),
        ));
    }
    let remaining = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .max(Duration::from_secs(1));
    let (job, logs) = poll_job(client, job.id, remaining, progress).await?;
    let failed = job.state != JobState::Succeeded;
    let machine = client.machine(m.id).await.ok();
    Ok(CallToolResult::json_with_error(
        &json!({ "saved_snapshot": saved_snapshot, "machine": machine, "job": job, "logs": logs }),
        failed,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteSnapshotArgs {
    machine: String,
    snapshot: String,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn delete_snapshot<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: DeleteSnapshotArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let job = client.delete_snapshot(m.id, &args.snapshot).await?;
    Ok(finish_machine_job(client, m.id, job, args.wait, timeout, false, progress).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MakeBaseImageArgs {
    machine: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    mode: MakeImageMode,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn make_base_image<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> ToolResult {
    let args: MakeBaseImageArgs = parse_args(args)?;
    let timeout = wait_timeout(config, args.timeout_secs, DEFAULT_MAKE_IMAGE_WAIT_SECS)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = MakeImageRequest {
        name: args.name,
        description: args.description,
        mode: args.mode,
        required_node_labels: Vec::new(),
    };
    let resp = client.make_image(m.id, &req).await?;
    if !args.wait {
        return Ok(CallToolResult::json(&resp));
    }
    let (job, logs) = poll_job(client, resp.job.id, timeout, progress).await?;
    let failed = job.state != JobState::Succeeded;
    let image = client
        .images()
        .await
        .ok()
        .and_then(|imgs| imgs.into_iter().find(|i| i.id == resp.image.id))
        .unwrap_or(resp.image);
    Ok(CallToolResult::json_with_error(
        &json!({ "image": image, "job": job, "logs": logs }),
        failed,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteImageArgs {
    image: String,
}

pub(super) async fn delete_image<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: DeleteImageArgs = parse_args(args)?;
    let query = args.image.trim();
    if query.is_empty() {
        return Err(ToolErr::msg("image must not be empty."));
    }
    let images = client.images().await?;
    let img = resolve_image_by_kind(&images, query, ImageKind::Golden)?;
    if img.custom.is_none() {
        return Err(ToolErr::msg(format!(
            "Refused: '{}' is a catalog image; only custom base images can be deleted through MCP.",
            img.name
        )));
    }
    if let Some(prefix) = config.prefix()
        && !img.name.starts_with(prefix)
    {
        return Err(ToolErr::msg(format!(
            "Refused: custom image '{}' does not start with the required --prefix '{prefix}'.",
            img.name
        )));
    }
    client.delete_image(img.id).await?;
    Ok(CallToolResult::json(&json!({
        "deleted": true,
        "id": img.id,
        "name": img.name,
    })))
}
