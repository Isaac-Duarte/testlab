//! Snapshot and custom base-image MCP tool handlers.

use std::time::Duration;

use lab_core::{ImageKind, JobState, MakeImageMode, MakeImageRequest};
use serde::Deserialize;
use serde_json::{Value, json};

use super::polling::{finish_machine_job, poll_job};
use super::{
    DEFAULT_WAIT_SECS, MachineOnlyArgs, default_true, parse_args, resolve_target_machine,
    wait_timeout,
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
) -> CallToolResult {
    let args: MachineOnlyArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match client.snapshots(m.id).await {
        Ok(snaps) => CallToolResult::json(&json!({
            "machine": m.name,
            "machine_id": m.id,
            "snapshots": snaps,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: CreateSnapshotArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.snapshot(m.id, &args.name, &args.description).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, false, progress).await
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
) -> CallToolResult {
    let args: RevertSnapshotArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let deadline = tokio::time::Instant::now() + timeout;

    let mut saved_snapshot: Option<Value> = None;
    if let Some(keep_name) = args
        .keep_current_as
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let snap_job = match client
            .snapshot(
                m.id,
                keep_name,
                &format!("Saved before reverting to '{}'", args.snapshot),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return CallToolResult::from_client_error(&e),
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match poll_job(
            client,
            snap_job.id,
            remaining.max(Duration::from_secs(1)),
            progress,
        )
        .await
        {
            Ok((job, logs)) if job.state == JobState::Succeeded => {
                saved_snapshot = Some(json!({ "name": keep_name, "job": job, "logs": logs }));
            }
            Ok((job, logs)) => {
                return CallToolResult::json_with_error(
                    &json!({
                        "error": format!("Failed to save current state as '{keep_name}'; revert aborted."),
                        "job": job,
                        "logs": logs,
                    }),
                    true,
                );
            }
            Err(e) => return CallToolResult::from_client_error(&e),
        }
    }

    let job = match client.revert(m.id, &args.snapshot).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({
            "saved_snapshot": saved_snapshot,
            "job": job,
        }));
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    match poll_job(
        client,
        job.id,
        remaining.max(Duration::from_secs(1)),
        progress,
    )
    .await
    {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let machine = client.machine(m.id).await.ok();
            CallToolResult::json_with_error(
                &json!({
                    "saved_snapshot": saved_snapshot,
                    "machine": machine,
                    "job": job,
                    "logs": logs,
                }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: DeleteSnapshotArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.delete_snapshot(m.id, &args.snapshot).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, false, progress).await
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
) -> CallToolResult {
    let args: MakeBaseImageArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_MAKE_IMAGE_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = MakeImageRequest {
        name: args.name,
        description: args.description,
        mode: args.mode,
        required_node_labels: Vec::new(),
    };
    let resp = match client.make_image(m.id, &req).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&resp);
    }
    match poll_job(client, resp.job.id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let image = client
                .images()
                .await
                .ok()
                .and_then(|imgs| imgs.into_iter().find(|i| i.id == resp.image.id))
                .unwrap_or(resp.image);
            CallToolResult::json_with_error(
                &json!({ "image": image, "job": job, "logs": logs }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
) -> CallToolResult {
    let args: DeleteImageArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let query = args.image.trim();
    if query.is_empty() {
        return CallToolResult::error("image must not be empty.");
    }
    let images = match client.images().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let img = match resolve_image_by_kind(&images, query, ImageKind::Golden) {
        Ok(i) => i,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if img.custom.is_none() {
        return CallToolResult::error(format!(
            "Refused: '{}' is a catalog image; only custom base images can be deleted through MCP.",
            img.name
        ));
    }
    if let Some(prefix) = config.prefix()
        && !img.name.starts_with(prefix)
    {
        return CallToolResult::error(format!(
            "Refused: custom image '{}' does not start with the required --prefix '{prefix}'.",
            img.name
        ));
    }
    match client.delete_image(img.id).await {
        Ok(()) => CallToolResult::json(&json!({
            "deleted": true,
            "id": img.id,
            "name": img.name,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}
