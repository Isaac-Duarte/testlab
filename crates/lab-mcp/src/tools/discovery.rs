//! Discovery and job inspection MCP tool handlers.

use lab_core::{Job, JobState, MachineState};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::polling::poll_job;
use super::{
    DEFAULT_WAIT_SECS, EmptyArgs, MachineOnlyArgs, default_true, parse_args, parse_uuid,
    resolve_target_machine, wait_timeout,
};
use crate::McpConfig;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

const RECENT_MACHINE_JOBS_LIMIT: usize = 20;

pub(super) async fn host_capacity<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.capacity().await {
        Ok(cap) => CallToolResult::json(&cap),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn list_nodes<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.nodes().await {
        Ok(nodes) => CallToolResult::json(&json!({
            "count": nodes.len(),
            "nodes": nodes,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn list_catalog<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.catalog().await {
        Ok(cat) => CallToolResult::json(&cat),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

pub(super) async fn list_images<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.images().await {
        Ok(imgs) => CallToolResult::json(&imgs),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMachinesArgs {
    state: Option<MachineState>,
    node_id: Option<String>,
    #[serde(default)]
    mine_only: bool,
    #[serde(default = "default_true")]
    in_prefix_only: bool,
}

pub(super) async fn list_machines<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: ListMachinesArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mut machines = match client.machines(true).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if args.mine_only {
        let me = match client.me().await {
            Ok(v) => v,
            Err(e) => return CallToolResult::from_client_error(&e),
        };
        machines.retain(|m| m.owner_id == me.id);
    }
    // Imported machines are never targetable through MCP, regardless of prefix settings.
    machines.retain(|m| !m.imported);
    if let Some(prefix) = config.prefix()
        && (args.in_prefix_only || config.enforce_prefix_on_list())
    {
        machines.retain(|m| m.name.starts_with(prefix));
    }
    if let Some(state) = args.state {
        machines.retain(|m| m.state == state);
    }
    if let Some(node_id) = args
        .node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        machines.retain(|m| m.node_id == node_id);
    }
    CallToolResult::json(&json!({
        "prefix": config.prefix(),
        "count": machines.len(),
        "machines": machines,
    }))
}

pub(super) async fn get_machine<T: ApiTransport + ?Sized>(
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
    let machine = match client.machine(m.id).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let snapshots = match client.snapshots(m.id).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let mut jobs = match client.jobs(Some(m.id)).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    jobs.truncate(RECENT_MACHINE_JOBS_LIMIT);
    CallToolResult::json(&json!({
        "machine": machine,
        "snapshots": snapshots,
        "recent_jobs": jobs,
    }))
}

pub(super) async fn list_recordings<T: ApiTransport + ?Sized>(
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
    match client.recordings(m.id).await {
        Ok(recordings) => CallToolResult::json(&json!({
            "machine_id": m.id,
            "machine_name": m.name,
            "count": recordings.len(),
            "recordings": recordings,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

/// Verify that `job_id` is accessible under the active MCP safety guardrails (`--prefix` and
/// non-imported machine isolation) and return the fetched [`Job`].
async fn enforce_job_access<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    job_id: Uuid,
) -> Result<Job, CallToolResult> {
    let job = client
        .job(job_id)
        .await
        .map_err(|e| CallToolResult::from_client_error(&e))?;
    match job.machine_id {
        Some(mid) => {
            // Enforce both --prefix and non-imported checks (and fail closed if the target
            // machine cannot be verified).
            resolve_target_machine(client, config, &mid.to_string()).await?;
        }
        None => {
            if let Some(prefix) = config.prefix() {
                return Err(CallToolResult::error(format!(
                    "Refused: job '{job_id}' is not associated with a '{prefix}*' machine."
                )));
            }
        }
    }
    Ok(job)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetJobArgs {
    job_id: String,
}

pub(super) async fn get_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GetJobArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match enforce_job_access(client, config, id).await {
        Ok(job) => CallToolResult::json(&job),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetJobLogsArgs {
    job_id: String,
    tail: Option<u32>,
}

pub(super) async fn get_job_logs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GetJobLogsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Some(n) = args.tail
        && !(1..=1000).contains(&n)
    {
        return CallToolResult::error(format!("tail must be between 1 and 1000 (got {n})."));
    }
    if let Err(r) = enforce_job_access(client, config, id).await {
        return r;
    }
    match client.job_log(id, args.tail).await {
        Ok(logs) => CallToolResult::json(&json!({ "job_id": id, "logs": logs })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitForJobArgs {
    job_id: String,
    timeout_secs: Option<u64>,
}

pub(super) async fn wait_for_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: WaitForJobArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if let Err(r) = enforce_job_access(client, config, id).await {
        return r;
    }
    match poll_job(client, id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            CallToolResult::json_with_error(&json!({ "job": job, "logs": logs }), failed)
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelJobArgs {
    job_id: String,
}

pub(super) async fn cancel_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: CancelJobArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let id = match parse_uuid(&args.job_id, "job_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    if let Err(r) = enforce_job_access(client, config, id).await {
        return r;
    }
    match client.cancel_job(id).await {
        Ok(job) => CallToolResult::json(&job),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}
