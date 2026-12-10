//! MCP tool dispatch, scope/prefix/safety guardrails, job polling, and zip extraction.

use std::io::Read as _;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    ClipboardAction, ClipboardRequest, CreateMachineRequest, CreateMachinesRequest,
    ExecShellOption, GuestExecRequest, GuestPullFileRequest, GuestPushFileRequest, Job, JobLogLine,
    JobState, KeepRunningRequest, Machine, MachineState, MakeImageRequest, MouseAction,
    MouseRequest, NetShaping, NetworkCondition, NetworkMode, Resources, SendKeysRequest,
    SetExpiryRequest, SizePreset, UiTreeRequest, WaitGuestRequest, WaitGuestResponse,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use super::McpConfig;
use super::error::{ClientError, ClientResult};
use super::helpers::{
    ResizeSpec, default_size_for, is_finished, job_state_label, parse_condition, resolve_image,
    resolve_profile, resolve_resize_request,
};
use super::protocol::{CallToolResult, ContentBlock, ProgressSink};
use super::schema::required_scope;
use super::transport::{ApiClient, ApiTransport};

const DEFAULT_WAIT_SECS: u64 = 600;
const DEFAULT_MAKE_IMAGE_WAIT_SECS: u64 = 1800;
const MAX_WAIT_SECS: u64 = 3600;
const POLL_INITIAL_MS: u64 = 500;
const POLL_MAX_MS: u64 = 2000;
const RECENT_JOB_LOG_LINES: u32 = 50;
const RECENT_MACHINE_JOBS_LIMIT: usize = 20;

const DEFAULT_MAX_LOG_FILE_BYTES: usize = 65_536;
const MAX_LOG_TOTAL_BYTES: usize = 256 * 1024;

/// Result of dispatching `tools/call`: either a normal MCP [`CallToolResult`] or an
/// unknown-tool error that the JSON-RPC layer reports as `-32602 Invalid params`.
pub(crate) enum DispatchOutcome {
    Result(CallToolResult),
    UnknownTool(String),
}

/// Dispatch one MCP tool call by name.
pub(crate) async fn dispatch<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    name: &str,
    arguments: Value,
    progress: Option<&ProgressSink>,
) -> DispatchOutcome {
    let Some(scope) = required_scope(name) else {
        return DispatchOutcome::UnknownTool(name.to_owned());
    };
    if let Some(allowed) = config.allowed_scopes()
        && !allowed.contains(&scope)
    {
        return DispatchOutcome::Result(CallToolResult::error(format!(
            "Refused: tool '{name}' requires scope '{scope}', which is not granted to this token."
        )));
    }

    let args = match arguments {
        Value::Null => json!({}),
        Value::Object(_) => arguments,
        _ => {
            return DispatchOutcome::Result(CallToolResult::error(
                "Tool arguments must be a JSON object.",
            ));
        }
    };

    let result = match name {
        // Discovery & Jobs
        "host_capacity" => host_capacity(client, args).await,
        "list_catalog" => list_catalog(client, args).await,
        "list_images" => list_images(client, args).await,
        "list_agent_profiles" => list_agent_profiles(client, args).await,
        "list_machines" => list_machines(client, config, args).await,
        "get_machine" => get_machine(client, config, args).await,
        "get_job" => get_job(client, args).await,
        "get_job_logs" => get_job_logs(client, args).await,
        "wait_for_job" => wait_for_job(client, config, args, progress).await,
        "cancel_job" => cancel_job(client, config, args).await,
        // VM Lifecycle
        "create_machine" => create_machine(client, config, args, progress).await,
        "create_machines" => create_machines(client, config, args, progress).await,
        "start_machine" => start_machine(client, config, args, progress).await,
        "stop_machine" => stop_machine(client, config, args, progress).await,
        "restart_machine" => restart_machine(client, config, args, progress).await,
        "resize_machine" => resize_machine(client, config, args, progress).await,
        "delete_machine" => delete_machine(client, config, args, progress).await,
        "set_expiry" => set_expiry(client, config, args).await,
        "keep_running" => keep_running(client, config, args).await,
        // Snapshots & Base Images
        "list_snapshots" => list_snapshots(client, config, args).await,
        "create_snapshot" => create_snapshot(client, config, args, progress).await,
        "revert_snapshot" => revert_snapshot(client, config, args, progress).await,
        "delete_snapshot" => delete_snapshot(client, config, args, progress).await,
        "make_base_image" => make_base_image(client, config, args, progress).await,
        // Network Conditions
        "get_network_options" => get_network_options(client, args).await,
        "set_network_condition" => set_network_condition(client, config, args).await,
        // ControlUp Agent E2E
        "install_agent" => install_agent(client, config, args, progress).await,
        "check_agent_status" => check_agent_status(client, config, args, progress).await,
        "collect_agent_logs" => collect_agent_logs(client, config, args, progress).await,
        "uninstall_agent" => uninstall_agent(client, config, args, progress).await,
        // Guest Inspection & Assertions
        "guest_wait" => guest_wait(client, config, args, progress).await,
        "guest_exec" => guest_exec(client, config, args, progress).await,
        "guest_screenshot" => guest_screenshot(client, config, args).await,
        "guest_push_file" => guest_push_file(client, config, args).await,
        "guest_pull_file" => guest_pull_file(client, config, args).await,
        "guest_unlock" => guest_unlock(client, config, args, progress).await,
        "guest_send_keys" => guest_send_keys(client, config, args).await,
        "guest_mouse" => guest_mouse(client, config, args).await,
        "guest_ui_tree" => guest_ui_tree(client, config, args).await,
        "guest_clipboard" => guest_clipboard(client, config, args).await,
        other => return DispatchOutcome::UnknownTool(other.to_owned()),
    };

    DispatchOutcome::Result(result)
}

fn parse_args<T: DeserializeOwned>(args: Value) -> Result<T, CallToolResult> {
    serde_json::from_value(args)
        .map_err(|e| CallToolResult::error(format!("Invalid arguments: {e}")))
}

fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, CallToolResult> {
    raw.trim().parse::<Uuid>().map_err(|_| {
        CallToolResult::error(format!("Invalid {field}: '{raw}' is not a valid UUID."))
    })
}

fn wait_timeout(
    config: &McpConfig,
    timeout_secs: Option<u64>,
    default_secs: u64,
) -> Result<Duration, CallToolResult> {
    let mut secs = timeout_secs.unwrap_or(default_secs);
    if secs == 0 || secs > MAX_WAIT_SECS {
        return Err(CallToolResult::error(format!(
            "timeout_secs must be between 1 and {MAX_WAIT_SECS} (got {secs})."
        )));
    }
    if let Some(cap) = config.max_sync_wait_secs() {
        secs = secs.min(cap.max(1));
    }
    Ok(Duration::from_secs(secs))
}

fn check_create_prefix(config: &McpConfig, name: &str) -> Result<(), CallToolResult> {
    if let Some(prefix) = config.prefix()
        && !name.starts_with(prefix)
    {
        return Err(CallToolResult::error(format!(
            "Refused: machine name '{name}' does not start with the required --prefix '{prefix}'."
        )));
    }
    Ok(())
}

/// True when `query` looks like a full UUID or a hex UUID prefix (at least 4 hex/dash
/// characters, matching `resolve_machine`).
fn looks_like_uuid_query(query: &str) -> bool {
    if query.parse::<Uuid>().is_ok() {
        return true;
    }
    query.len() >= 4 && query.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Resolve a machine by name, UUID, or UUID prefix and enforce MCP safety guardrails:
/// imported machines are always refused, and when `prefix` is set the machine's name
/// must start with that prefix.
async fn resolve_target_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    query: &str,
) -> Result<Machine, CallToolResult> {
    if let Some(prefix) = config.prefix()
        && !query.starts_with(prefix)
        && !looks_like_uuid_query(query)
    {
        return Err(CallToolResult::error(format!(
            "Refused: machine name '{query}' is outside the allowed --prefix '{prefix}' \
             (this MCP server only operates on '{prefix}*' machines)."
        )));
    }
    let machine = client.resolve(query).await.map_err(|e| {
        if let Some(prefix) = config.prefix()
            && !query.starts_with(prefix)
            && matches!(
                e,
                ClientError::Local { .. } | ClientError::Api { status: 404, .. }
            )
        {
            return CallToolResult::error(format!(
                "{} (Note: this MCP server is scoped to --prefix '{prefix}' and only operates on '{prefix}*' machines.)",
                e.message()
            ));
        }
        CallToolResult::from_client_error(&e)
    })?;
    if machine.imported {
        return Err(CallToolResult::error(format!(
            "Refused: '{}' ({}) is an imported machine and cannot be targeted through labctl mcp.",
            machine.name, machine.id
        )));
    }
    if let Some(prefix) = config.prefix()
        && !machine.name.starts_with(prefix)
    {
        return Err(CallToolResult::error(format!(
            "Refused: target '{query}' is outside the allowed --prefix '{prefix}' \
             (this MCP server only operates on '{prefix}*' machines)."
        )));
    }
    Ok(machine)
}

fn emit_progress(progress: Option<&ProgressSink>, total: Option<f64>, message: impl Into<String>) {
    if let Some(sink) = progress {
        sink.emit(total, message);
    }
}

/// Format a concise status line for a [`Job`].
fn job_status_summary(job: &Job) -> String {
    let label = job
        .step_label
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!job.message.trim().is_empty()).then_some(job.message.as_str()));
    match (job.progress, label) {
        (Some(p), Some(msg)) => format!("[{:.0}%] {msg}", (p * 100.0).clamp(0.0, 100.0)),
        (None, Some(msg)) => msg.to_owned(),
        (Some(p), None) => format!(
            "[{:.0}%] Job {}",
            (p * 100.0).clamp(0.0, 100.0),
            job_state_label(job.state)
        ),
        (None, None) => format!("Job {}", job_state_label(job.state)),
    }
}

/// Poll `job_id` with gentle backoff (500 ms -> 2 s) until it reaches a terminal state or
/// `timeout` elapses, emitting incremental [`super::protocol::ProgressEvent`] updates when `progress` is set,
/// then return the terminal [`Job`] and its recent log lines.
async fn poll_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    job_id: Uuid,
    timeout: Duration,
    progress: Option<&ProgressSink>,
) -> ClientResult<(Job, Vec<JobLogLine>)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut delay = Duration::from_millis(POLL_INITIAL_MS);
    let mut seen_logs: usize = 0;
    let mut last_status: Option<String> = None;
    loop {
        let job = client.job(job_id).await?;
        let logs = if progress.is_some() || is_finished(&job) {
            client
                .job_log(job_id, Some(RECENT_JOB_LOG_LINES))
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        if let Some(sink) = progress {
            let mut emitted_log = false;
            if logs.len() > seen_logs {
                for line in &logs[seen_logs..] {
                    let msg = line.message.trim();
                    if !msg.is_empty() {
                        sink.emit(None, msg);
                        emitted_log = true;
                    }
                }
                seen_logs = logs.len();
            }
            let status = job_status_summary(&job);
            if !emitted_log && last_status.as_deref() != Some(status.as_str()) {
                sink.emit(None, status.clone());
                last_status = Some(status);
            }
            if is_finished(&job) {
                let done_msg = format!("Job {}", job_state_label(job.state));
                if last_status.as_deref() != Some(done_msg.as_str()) {
                    sink.emit(None, done_msg);
                }
            }
        }

        if is_finished(&job) {
            return Ok((job, logs));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(ClientError::local(
                format!(
                    "job {job_id} is still {} after {}s",
                    job_state_label(job.state),
                    timeout.as_secs()
                ),
                Some("The job is still running in labd; call wait_for_job to continue waiting."),
            ));
        }
        let sleep_for = delay.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(sleep_for).await;
        delay = Duration::from_millis((delay.as_millis() as u64 * 3 / 2).min(POLL_MAX_MS));
    }
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineOnlyArgs {
    machine: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineWaitArgs {
    machine: String,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

// ---- Discovery & Jobs ----

async fn host_capacity<T: ApiTransport + ?Sized>(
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

async fn list_catalog<T: ApiTransport + ?Sized>(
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

async fn list_images<T: ApiTransport + ?Sized>(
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

async fn list_agent_profiles<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: Value,
) -> CallToolResult {
    if let Err(r) = parse_args::<EmptyArgs>(args) {
        return r;
    }
    match client.agent_profiles().await {
        Ok(profiles) => CallToolResult::json(&profiles),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMachinesArgs {
    state: Option<MachineState>,
    #[serde(default)]
    mine_only: bool,
    #[serde(default = "default_true")]
    in_prefix_only: bool,
}

async fn list_machines<T: ApiTransport + ?Sized>(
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
    if let Some(prefix) = config.prefix()
        && (args.in_prefix_only || config.enforce_prefix_on_list())
    {
        machines.retain(|m| m.name.starts_with(prefix) && !m.imported);
    }
    if let Some(state) = args.state {
        machines.retain(|m| m.state == state);
    }
    CallToolResult::json(&json!({
        "prefix": config.prefix(),
        "count": machines.len(),
        "machines": machines,
    }))
}

async fn get_machine<T: ApiTransport + ?Sized>(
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetJobArgs {
    job_id: String,
}

async fn get_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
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
    match client.job(id).await {
        Ok(job) => CallToolResult::json(&job),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetJobLogsArgs {
    job_id: String,
    tail: Option<u32>,
}

async fn get_job_logs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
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

async fn wait_for_job<T: ApiTransport + ?Sized>(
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

async fn cancel_job<T: ApiTransport + ?Sized>(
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
    // Enforce --prefix / non-imported isolation even in stdio mode where labd may not see --prefix.
    if let Some(prefix) = config.prefix() {
        let job = match client.job(id).await {
            Ok(j) => j,
            Err(e) => return CallToolResult::from_client_error(&e),
        };
        match job.machine_id {
            Some(mid) => {
                if let Err(r) = resolve_target_machine(client, config, &mid.to_string()).await {
                    return r;
                }
            }
            None => {
                return CallToolResult::error(format!(
                    "Refused: job '{id}' is not associated with a '{prefix}*' machine."
                ));
            }
        }
    }
    match client.cancel_job(id).await {
        Ok(job) => CallToolResult::json(&job),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

// ---- VM Lifecycle ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMachineArgs {
    name: String,
    os_variant: Option<String>,
    base_image_id: Option<String>,
    size: Option<SizePreset>,
    vcpus: Option<u32>,
    memory_mib: Option<u64>,
    disk_gib: Option<u64>,
    agent_profile_id: Option<String>,
    #[serde(default = "default_true")]
    take_clean_snapshot: bool,
    expires_in_days: Option<u32>,
    network_condition: Option<Value>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

fn parse_network_condition_value(v: Value) -> Result<NetworkCondition, CallToolResult> {
    match v {
        Value::String(s) => {
            parse_condition(&s, None, None).map_err(|e| CallToolResult::from_client_error(&e))
        }
        other @ Value::Object(_) => serde_json::from_value(other)
            .map_err(|e| CallToolResult::error(format!("Invalid network_condition object: {e}"))),
        _ => Err(CallToolResult::error(
            "network_condition must be a mode/preset string or a NetworkCondition object.",
        )),
    }
}

async fn build_create_machine_request<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    args: CreateMachineArgs,
) -> Result<CreateMachineRequest, CallToolResult> {
    let base_image = match &args.base_image_id {
        Some(q) => {
            let images = client
                .images()
                .await
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            let img =
                resolve_image(&images, q).map_err(|e| CallToolResult::from_client_error(&e))?;
            Some(img.clone())
        }
        None => None,
    };

    let variant = match (&args.os_variant, &base_image) {
        (Some(v), _) => v.clone(),
        (None, Some(img)) => img.catalog_id.clone(),
        (None, None) => {
            return Err(CallToolResult::error(
                "Specify os_variant (see list_catalog) or base_image_id (see list_images).",
            ));
        }
    };

    let catalog = client
        .catalog()
        .await
        .map_err(|e| CallToolResult::from_client_error(&e))?;
    let Some(entry) = catalog.os.iter().find(|o| o.id == variant) else {
        return Err(CallToolResult::error(format!(
            "Unknown os_variant '{variant}'. Call list_catalog to see valid catalog IDs."
        )));
    };

    let any_custom = args.vcpus.is_some() || args.memory_mib.is_some() || args.disk_gib.is_some();
    let (size, resources) = if any_custom {
        match (args.vcpus, args.memory_mib, args.disk_gib) {
            (Some(vcpus), Some(memory_mib), Some(disk_gib)) => (
                SizePreset::Custom,
                Some(Resources {
                    vcpus,
                    memory_mib,
                    disk_gib,
                }),
            ),
            _ => {
                return Err(CallToolResult::error(
                    "Custom resources require all three fields: vcpus, memory_mib, and disk_gib.",
                ));
            }
        }
    } else {
        let size = args
            .size
            .unwrap_or_else(|| default_size_for(&catalog, entry));
        if size == SizePreset::Custom {
            return Err(CallToolResult::error(
                "size='custom' requires vcpus, memory_mib, and disk_gib.",
            ));
        }
        (size, None)
    };

    let agent_profile_id = match &args.agent_profile_id {
        Some(q) => {
            let profiles = client
                .agent_profiles()
                .await
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            let p = resolve_profile(&profiles, Some(q))
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            Some(p.id)
        }
        None => None,
    };

    let network_condition = match args.network_condition {
        Some(v) => match parse_network_condition_value(v)? {
            c if c.is_normal() => None,
            c => Some(c),
        },
        None => None,
    };

    Ok(CreateMachineRequest {
        name: args.name,
        os: entry.os,
        os_variant: variant,
        size,
        resources,
        agent_profile_id,
        take_clean_snapshot: args.take_clean_snapshot,
        network: None,
        expires_in_days: args.expires_in_days,
        base_image_id: base_image.map(|i| i.id),
        network_condition,
    })
}

async fn create_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: CreateMachineArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if let Err(r) = check_create_prefix(config, &args.name) {
        return r;
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let wait = args.wait;
    let req = match build_create_machine_request(client, args).await {
        Ok(r) => r,
        Err(r) => return r,
    };

    let created = match client.create_machine(&req).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    if !wait {
        return CallToolResult::json(&created);
    }

    match poll_job(client, created.job.id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let machine = client
                .machine(created.machine.id)
                .await
                .unwrap_or(created.machine);
            CallToolResult::json_with_error(
                &json!({ "machine": machine, "job": job, "logs": logs }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMachinesArgs {
    name: String,
    count: u32,
    os_variant: Option<String>,
    base_image_id: Option<String>,
    size: Option<SizePreset>,
    vcpus: Option<u32>,
    memory_mib: Option<u64>,
    disk_gib: Option<u64>,
    agent_profile_id: Option<String>,
    #[serde(default = "default_true")]
    take_clean_snapshot: bool,
    expires_in_days: Option<u32>,
    network_condition: Option<Value>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

async fn create_machines<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: CreateMachinesArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if !(2..=10).contains(&args.count) {
        return CallToolResult::error(format!(
            "count must be between 2 and 10 (got {}).",
            args.count
        ));
    }
    if let Err(r) = check_create_prefix(config, &args.name) {
        return r;
    }
    for i in 1..=args.count {
        let generated = format!("{}-{i}", args.name);
        if let Err(r) = check_create_prefix(config, &generated) {
            return r;
        }
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let count = args.count;
    let wait = args.wait;
    let base_req = match build_create_machine_request(
        client,
        CreateMachineArgs {
            name: args.name,
            os_variant: args.os_variant,
            base_image_id: args.base_image_id,
            size: args.size,
            vcpus: args.vcpus,
            memory_mib: args.memory_mib,
            disk_gib: args.disk_gib,
            agent_profile_id: args.agent_profile_id,
            take_clean_snapshot: args.take_clean_snapshot,
            expires_in_days: args.expires_in_days,
            network_condition: args.network_condition,
            wait,
            timeout_secs: args.timeout_secs,
        },
    )
    .await
    {
        Ok(r) => r,
        Err(r) => return r,
    };

    let batch = match client
        .create_machines(&CreateMachinesRequest {
            machine: base_req,
            count,
        })
        .await
    {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };

    if !wait {
        return CallToolResult::json(&batch);
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let total = batch.machines.len();
    emit_progress(
        progress,
        None,
        format!("Queued {total} machine creation jobs"),
    );

    let mut results = Vec::with_capacity(total);
    let mut any_failed = false;
    for (idx, item) in batch.machines.into_iter().enumerate() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return CallToolResult::error(format!(
                "Timed out after {}s waiting for batch machine {} of {total} ('{}').",
                timeout.as_secs(),
                idx + 1,
                item.machine.name
            ));
        }
        emit_progress(
            progress,
            None,
            format!(
                "Waiting for machine {} of {total}: '{}'",
                idx + 1,
                item.machine.name
            ),
        );
        match poll_job(client, item.job.id, remaining, progress).await {
            Ok((job, logs)) => {
                if job.state != JobState::Succeeded {
                    any_failed = true;
                }
                let machine = client
                    .machine(item.machine.id)
                    .await
                    .unwrap_or(item.machine);
                results.push(json!({
                    "machine": machine,
                    "job": job,
                    "logs": logs,
                }));
            }
            Err(e) => return CallToolResult::from_client_error(&e),
        }
    }

    CallToolResult::json_with_error(
        &json!({
            "count": results.len(),
            "all_succeeded": !any_failed,
            "machines": results,
        }),
        any_failed,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetExpiryArgs {
    machine: String,
    expires_in_days: Option<u32>,
    #[serde(default)]
    never: bool,
}

async fn set_expiry<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: SetExpiryArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.never && args.expires_in_days.is_some() {
        return CallToolResult::error(
            "Pass either expires_in_days (1-365) or never=true, not both.",
        );
    }
    if !args.never && args.expires_in_days.is_none() {
        return CallToolResult::error(
            "Specify expires_in_days (1-365) or set never=true to clear automatic deletion.",
        );
    }
    if let Some(d) = args.expires_in_days
        && !(1..=365).contains(&d)
    {
        return CallToolResult::error(format!(
            "expires_in_days must be between 1 and 365 (got {d})."
        ));
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = SetExpiryRequest {
        expires_in_days: if args.never {
            None
        } else {
            args.expires_in_days
        },
    };
    match client.set_expiry(m.id, &req).await {
        Ok(machine) => CallToolResult::json(&machine),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepRunningArgs {
    machine: String,
    keep_running: bool,
}

async fn keep_running<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: KeepRunningArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = KeepRunningRequest {
        keep_running: args.keep_running,
    };
    match client.set_keep_running(m.id, &req).await {
        Ok(machine) => CallToolResult::json(&machine),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

async fn finish_machine_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    job: Job,
    wait: bool,
    timeout: Duration,
    refetch_machine: bool,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    if !wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            if refetch_machine
                && !failed
                && let Ok(machine) = client.machine(machine_id).await
            {
                return CallToolResult::json(&json!({
                    "machine": machine,
                    "job": job,
                    "logs": logs,
                }));
            }
            CallToolResult::json_with_error(&json!({ "job": job, "logs": logs }), failed)
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartOrRestartArgs {
    machine: String,
    #[serde(default = "default_true")]
    wait: bool,
    #[serde(default)]
    wait_for_guest: bool,
    timeout_secs: Option<u64>,
}

struct BootWaitOptions {
    wait: bool,
    wait_for_guest: bool,
    wait_for_reboot: bool,
    timeout: Duration,
}

async fn finish_boot_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    machine: &Machine,
    job: Job,
    opts: BootWaitOptions,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    if !opts.wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    let started = tokio::time::Instant::now();
    match poll_job(client, job.id, opts.timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let refreshed = if !failed {
                client.machine(machine.id).await.ok()
            } else {
                None
            };
            if failed || !opts.wait_for_guest {
                if let Some(m) = refreshed {
                    return CallToolResult::json(&json!({
                        "machine": m,
                        "job": job,
                        "logs": logs,
                    }));
                }
                return CallToolResult::json_with_error(
                    &json!({ "job": job, "logs": logs }),
                    failed,
                );
            }
            let remaining_secs = opts
                .timeout
                .saturating_sub(started.elapsed())
                .as_secs()
                .clamp(1, 600) as u32;
            let guest_budget = match config.max_sync_wait_secs() {
                Some(cap) => remaining_secs.min(cap.clamp(1, 600) as u32),
                None => remaining_secs.min(180),
            };
            let guest_ready = match wait_for_guest_with_progress(
                client,
                machine.id,
                &machine.name,
                guest_budget,
                opts.wait_for_reboot,
                progress,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => return CallToolResult::from_client_error(&e),
            };
            let refreshed = client.machine(machine.id).await.ok().or(refreshed);
            CallToolResult::json(&json!({
                "machine": refreshed,
                "job": job,
                "logs": logs,
                "guest_ready": guest_ready,
            }))
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

async fn start_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: StartOrRestartArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.wait_for_guest && !args.wait {
        return CallToolResult::error("wait_for_guest=true requires wait=true.");
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.start(m.id).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_boot_job(
        client,
        config,
        &m,
        job,
        BootWaitOptions {
            wait: args.wait,
            wait_for_guest: args.wait_for_guest,
            wait_for_reboot: false,
            timeout,
        },
        progress,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopMachineArgs {
    machine: String,
    #[serde(default)]
    force: bool,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

async fn stop_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: StopMachineArgs = match parse_args(args) {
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
    let job = match client.stop(m.id, args.force).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, true, progress).await
}

async fn restart_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: StartOrRestartArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.wait_for_guest && !args.wait {
        return CallToolResult::error("wait_for_guest=true requires wait=true.");
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.reboot(m.id).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_boot_job(
        client,
        config,
        &m,
        job,
        BootWaitOptions {
            wait: args.wait,
            wait_for_guest: args.wait_for_guest,
            wait_for_reboot: true,
            timeout,
        },
        progress,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResizeMachineArgs {
    machine: String,
    size: Option<SizePreset>,
    vcpus: Option<u32>,
    memory_mib: Option<u64>,
    disk_gib: Option<u64>,
    #[serde(default)]
    restart: bool,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

async fn resize_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: ResizeMachineArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if args.size == Some(SizePreset::Custom) {
        return CallToolResult::error(
            "size must be 'small', 'medium', or 'large' (omit size to set individual vcpus, memory_mib, or disk_gib fields).",
        );
    }
    if args.size.is_none()
        && args.vcpus.is_none()
        && args.memory_mib.is_none()
        && args.disk_gib.is_none()
    {
        return CallToolResult::error(
            "Specify at least one of size, vcpus, memory_mib, or disk_gib.",
        );
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let catalog = if args.size.is_some() {
        match client.catalog().await {
            Ok(cat) => Some(cat),
            Err(e) => return CallToolResult::from_client_error(&e),
        }
    } else {
        None
    };
    let (req, _) = match resolve_resize_request(
        &m,
        catalog.as_ref(),
        ResizeSpec {
            size: args.size,
            vcpus: args.vcpus,
            memory_mib: args.memory_mib,
            disk_gib: args.disk_gib,
            restart: args.restart,
        },
    ) {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let job = match client.resize_machine(m.id, &req).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, true, progress).await
}

async fn delete_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MachineWaitArgs = match parse_args(args) {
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
    let job = match client.delete_machine(m.id, &m.name).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, false, progress).await
}

// ---- Snapshots & Base Images ----

async fn list_snapshots<T: ApiTransport + ?Sized>(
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

async fn create_snapshot<T: ApiTransport + ?Sized>(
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

async fn revert_snapshot<T: ApiTransport + ?Sized>(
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

async fn delete_snapshot<T: ApiTransport + ?Sized>(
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
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

async fn make_base_image<T: ApiTransport + ?Sized>(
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

// ---- Network Conditions ----

async fn get_network_options<T: ApiTransport + ?Sized>(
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

async fn set_network_condition<T: ApiTransport + ?Sized>(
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

// ---- ControlUp Agent E2E ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallAgentArgs {
    machine: String,
    profile_id: String,
    #[serde(default)]
    start_on_first_boot: bool,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

async fn install_agent<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: InstallAgentArgs = match parse_args(args) {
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
    let profiles = match client.agent_profiles().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let profile = match resolve_profile(&profiles, Some(&args.profile_id)) {
        Ok(p) => p,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let job = match client
        .agent_action(
            m.id,
            "install",
            Some(json!({
                "profile_id": profile.id,
                "start_on_first_boot": args.start_on_first_boot,
            })),
        )
        .await
    {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_agent_job(client, m.id, job, args.wait, timeout, progress).await
}

async fn check_agent_status<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MachineWaitArgs = match parse_args(args) {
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
    let job = match client.agent_action(m.id, "check", None).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_agent_job(client, m.id, job, args.wait, timeout, progress).await
}

async fn uninstall_agent<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MachineWaitArgs = match parse_args(args) {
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
    let job = match client.agent_action(m.id, "uninstall", None).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_agent_job(client, m.id, job, args.wait, timeout, progress).await
}

async fn finish_agent_job<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    job: Job,
    wait: bool,
    timeout: Duration,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    if !wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    match poll_job(client, job.id, timeout, progress).await {
        Ok((job, logs)) => {
            let failed = job.state != JobState::Succeeded;
            let agent = client.machine_agent(machine_id).await.ok();
            CallToolResult::json_with_error(
                &json!({ "job": job, "agent": agent, "logs": logs }),
                failed,
            )
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CollectAgentLogsArgs {
    machine: String,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
    max_file_bytes: Option<usize>,
}

async fn collect_agent_logs<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: CollectAgentLogsArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let max_file_bytes = args.max_file_bytes.unwrap_or(DEFAULT_MAX_LOG_FILE_BYTES);
    if max_file_bytes == 0 || max_file_bytes > MAX_LOG_TOTAL_BYTES {
        return CallToolResult::error(format!(
            "max_file_bytes must be between 1 and {MAX_LOG_TOTAL_BYTES} (got {max_file_bytes})."
        ));
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let job = match client.agent_action(m.id, "logs", None).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
        return CallToolResult::json(&json!({ "job": job }));
    }
    let (job, job_logs) = match poll_job(client, job.id, timeout, progress).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if job.state != JobState::Succeeded {
        return CallToolResult::json_with_error(&json!({ "job": job, "logs": job_logs }), true);
    }
    let zip_bytes = match client.agent_logs_zip(m.id, job.id).await {
        Ok(b) => b,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    match extract_logs_zip(&zip_bytes, max_file_bytes, MAX_LOG_TOTAL_BYTES) {
        Ok(extracted) => CallToolResult::json(&json!({
            "machine": m.name,
            "job": job,
            "zip_size_bytes": zip_bytes.len(),
            "file_count": extracted.files.len(),
            "total_bytes_returned": extracted.total_bytes,
            "truncated": extracted.truncated,
            "files": extracted.files,
        })),
        Err(msg) => CallToolResult::error(msg),
    }
}

/// Extracted UTF-8 files from a collected agent logs zip archive.
pub struct ExtractedZip {
    pub files: Vec<Value>,
    pub total_bytes: usize,
    pub truncated: bool,
}

/// Extract UTF-8 text entries from a collected agent logs zip archive with strict per-file
/// and total byte caps (using `Read::take` to guard against oversized entries).
pub fn extract_logs_zip(
    zip_bytes: &[u8],
    max_file_bytes: usize,
    max_total_bytes: usize,
) -> Result<ExtractedZip, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|e| format!("Failed to open collected agent logs zip: {e}"))?;
    let mut files = Vec::new();
    let mut total_bytes = 0usize;
    let mut any_truncated = false;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry #{i}: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| format!("Invalid zip entry name at #{i}: {e}"))?
            .into_owned();
        let size_bytes = entry.size();
        let remaining = max_total_bytes.saturating_sub(total_bytes);
        if remaining == 0 {
            any_truncated = true;
            files.push(json!({
                "name": name,
                "size_bytes": size_bytes,
                "truncated": true,
                "omitted": "total extracted log size limit reached",
            }));
            continue;
        }
        let cap = max_file_bytes.min(remaining);
        let mut buf = Vec::with_capacity(cap.min(16 * 1024));
        entry
            .take((cap + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed to extract '{name}' from zip: {e}"))?;

        let mut file_truncated = buf.len() > cap;
        if file_truncated {
            buf.truncate(cap);
            any_truncated = true;
        }

        match decode_utf8_prefix(&buf, file_truncated) {
            Some(text) => {
                total_bytes += text.len();
                if size_bytes as usize > text.len() {
                    file_truncated = true;
                    any_truncated = true;
                }
                files.push(json!({
                    "name": name,
                    "size_bytes": size_bytes,
                    "truncated": file_truncated,
                    "content": text,
                }));
            }
            None => {
                files.push(json!({
                    "name": name,
                    "size_bytes": size_bytes,
                    "binary": true,
                }));
            }
        }
    }

    Ok(ExtractedZip {
        files,
        total_bytes,
        truncated: any_truncated,
    })
}

/// Decode `bytes` as UTF-8 text when it contains no NUL bytes. If `was_truncated` is true and
/// the cut landed inside a multi-byte UTF-8 sequence, trims the trailing incomplete bytes.
fn decode_utf8_prefix(bytes: &[u8], was_truncated: bool) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s.to_owned()),
        Err(e) if was_truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()])
                .ok()
                .map(str::to_owned)
        }
        Err(_) => None,
    }
}

// ---- Guest Inspection & Assertions ----

const DEFAULT_GUEST_WAIT_SECS: u32 = 120;
const MAX_GUEST_WAIT_SECS: u32 = 600;
const GUEST_WAIT_PROGRESS_CHUNK_SECS: u32 = 10;
const GUEST_WAIT_REBOOT_FIRST_CHUNK_SECS: u32 = 30;

async fn wait_for_guest_with_progress<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    machine_id: Uuid,
    machine_name: &str,
    total_timeout_secs: u32,
    wait_for_reboot: bool,
    progress: Option<&ProgressSink>,
) -> ClientResult<WaitGuestResponse> {
    let started = tokio::time::Instant::now();
    let total_budget = Duration::from_secs(u64::from(total_timeout_secs));
    let deadline = started + total_budget;

    if wait_for_reboot {
        emit_progress(
            progress,
            None,
            format!("Waiting for '{machine_name}' to reboot and QEMU guest agent to respond..."),
        );
    } else {
        emit_progress(
            progress,
            None,
            format!("Waiting for QEMU guest agent on '{machine_name}'..."),
        );
    }

    let mut first = true;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(WaitGuestResponse {
                ready: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        let rem_secs = remaining.as_secs().clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32;
        let chunk_secs = if progress.is_some() {
            let max_chunk = if first && wait_for_reboot {
                GUEST_WAIT_REBOOT_FIRST_CHUNK_SECS
            } else {
                GUEST_WAIT_PROGRESS_CHUNK_SECS
            };
            rem_secs.min(max_chunk)
        } else {
            rem_secs
        };

        let resp = client
            .wait_guest(
                machine_id,
                &WaitGuestRequest {
                    timeout_secs: Some(chunk_secs),
                    wait_for_reboot: first && wait_for_reboot,
                },
            )
            .await?;
        first = false;

        if resp.ready {
            emit_progress(
                progress,
                None,
                format!("QEMU guest agent on '{machine_name}' is ready."),
            );
            return Ok(WaitGuestResponse {
                ready: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        if tokio::time::Instant::now() >= deadline {
            emit_progress(
                progress,
                None,
                format!(
                    "Timed out after {total_timeout_secs}s waiting for QEMU guest agent on '{machine_name}'."
                ),
            );
            return Ok(WaitGuestResponse {
                ready: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
        emit_progress(
            progress,
            None,
            format!(
                "Waiting for QEMU guest agent on '{machine_name}' ({}s / {total_timeout_secs}s)...",
                started.elapsed().as_secs()
            ),
        );
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestWaitArgs {
    machine: String,
    timeout_secs: Option<u32>,
    #[serde(default)]
    wait_for_reboot: bool,
}

async fn guest_wait<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: GuestWaitArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let mut timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_GUEST_WAIT_SECS);
    if !(1..=MAX_GUEST_WAIT_SECS).contains(&timeout_secs) {
        return CallToolResult::error(format!(
            "timeout_secs must be between 1 and {MAX_GUEST_WAIT_SECS} (got {timeout_secs})."
        ));
    }
    if let Some(cap) = config.max_sync_wait_secs() {
        timeout_secs = timeout_secs.min(cap.clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32);
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match wait_for_guest_with_progress(
        client,
        m.id,
        &m.name,
        timeout_secs,
        args.wait_for_reboot,
        progress,
    )
    .await
    {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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

async fn guest_exec<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: GuestExecArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if args.wait_for_guest {
        let mut wait_secs = DEFAULT_GUEST_WAIT_SECS;
        if let Some(cap) = config.max_sync_wait_secs() {
            wait_secs = wait_secs.min(cap.clamp(1, u64::from(MAX_GUEST_WAIT_SECS)) as u32);
        }
        match wait_for_guest_with_progress(client, m.id, &m.name, wait_secs, false, progress).await
        {
            Ok(resp) if resp.ready => {}
            Ok(resp) => {
                return CallToolResult::error(format!(
                    "QEMU guest agent on '{}' did not become ready within {}ms.",
                    m.name, resp.elapsed_ms
                ));
            }
            Err(e) => return CallToolResult::from_client_error(&e),
        }
    }
    let req = GuestExecRequest {
        command: args.command,
        args: args.args,
        shell: args.shell,
        interactive: args.interactive,
        timeout_secs: args.timeout_secs,
    };
    match client.guest_exec(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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
}

async fn guest_screenshot<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestScreenshotArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let region = args.region.map(|r| (r.x, r.y, r.width, r.height));
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let png = match client.guest_screenshot(m.id, args.grid, region).await {
        Ok(b) => b,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let data = B64.encode(&png);
    let grid_note = if args.grid {
        " with full-screen coordinate grid"
    } else {
        ""
    };
    let summary = match (region, lab_core::mouse::png_dimensions(&png)) {
        (Some((rx, ry, rw, rh)), _) => format!(
            "Captured cropped PNG screenshot of '{}' (crop origin ({rx}, {ry}), {rw}x{rh} px{grid_note}, {} bytes). Pass full-screen pixel coordinates (matching the grid labels, starting at ({rx}, {ry})) to guest_mouse.",
            m.name,
            png.len()
        ),
        (None, Some((w, h))) => format!(
            "Captured PNG screenshot of '{}' ({w}x{h} px{grid_note}, {} bytes). Pass pixel coordinates in this {w}x{h} space to guest_mouse.",
            m.name,
            png.len()
        ),
        (None, None) => format!(
            "Captured PNG screenshot of '{}' ({} bytes).",
            m.name,
            png.len()
        ),
    };
    CallToolResult::blocks(vec![
        ContentBlock::Image {
            data,
            mime_type: "image/png".to_owned(),
        },
        ContentBlock::Text { text: summary },
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestPushFileArgs {
    machine: String,
    path: String,
    content: Option<String>,
    content_base64: Option<String>,
}

async fn guest_push_file<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestPushFileArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let (content_base64, bytes_written) = match (args.content, args.content_base64) {
        (Some(text), None) => {
            let len = text.len();
            (B64.encode(text.as_bytes()), len)
        }
        (None, Some(b64)) => match B64.decode(&b64) {
            Ok(decoded) => (b64, decoded.len()),
            Err(e) => return CallToolResult::error(format!("Invalid content_base64: {e}")),
        },
        (Some(_), Some(_)) => {
            return CallToolResult::error(
                "Provide either 'content' or 'content_base64', not both.",
            );
        }
        (None, None) => {
            return CallToolResult::error(
                "Provide exactly one of 'content' (UTF-8 text) or 'content_base64'.",
            );
        }
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = GuestPushFileRequest {
        path: args.path.clone(),
        content_base64,
    };
    match client.guest_push_file(m.id, &req).await {
        Ok(()) => CallToolResult::json(&json!({
            "machine": m.name,
            "path": args.path,
            "bytes_written": bytes_written,
        })),
        Err(e) => CallToolResult::from_client_error(&e),
    }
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

async fn guest_pull_file<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestPullFileArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = GuestPullFileRequest {
        path: args.path.clone(),
        max_bytes: args.max_bytes,
    };
    let resp = match client.guest_pull_file(m.id, &req).await {
        Ok(r) => r,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if args.as_text
        && let Ok(bytes) = B64.decode(&resp.content_base64)
        && let Some(text) = decode_utf8_prefix(&bytes, resp.truncated)
    {
        return CallToolResult::json(&json!({
            "path": args.path,
            "size_bytes": resp.size_bytes,
            "truncated": resp.truncated,
            "encoding": "utf-8",
            "content": text,
        }));
    }
    CallToolResult::json(&json!({
        "path": args.path,
        "size_bytes": resp.size_bytes,
        "truncated": resp.truncated,
        "encoding": "base64",
        "content_base64": resp.content_base64,
    }))
}

async fn guest_unlock<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MachineOnlyArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    emit_progress(
        progress,
        None,
        format!("Unlocking console desktop for '{}'...", m.name),
    );
    match client.guest_unlock(m.id).await {
        Ok(resp) => {
            emit_progress(
                progress,
                None,
                format!("Unlock finished ({}): {}", resp.method, resp.detail),
            );
            CallToolResult::json(&resp)
        }
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestSendKeysArgs {
    machine: String,
    #[serde(default)]
    keys: Vec<String>,
    text: Option<String>,
    delay_ms: Option<u32>,
}

async fn guest_send_keys<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestSendKeysArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    if args.keys.is_empty() && args.text.as_deref().is_none_or(str::is_empty) {
        return CallToolResult::error("Provide at least one key in 'keys' or non-empty 'text'.");
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = SendKeysRequest {
        keys: args.keys,
        text: args.text,
        delay_ms: args.delay_ms,
    };
    match client.guest_send_keys(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestMouseArgs {
    machine: String,
    action: MouseAction,
    x: u32,
    y: u32,
    to_x: Option<u32>,
    to_y: Option<u32>,
    scroll_delta: Option<i32>,
    screen_width: Option<u32>,
    screen_height: Option<u32>,
}

async fn guest_mouse<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestMouseArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = MouseRequest {
        action: args.action,
        x: args.x,
        y: args.y,
        to_x: args.to_x,
        to_y: args.to_y,
        scroll_delta: args.scroll_delta,
        screen_width: args.screen_width,
        screen_height: args.screen_height,
    };
    match client.guest_mouse(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestUiTreeArgs {
    machine: String,
    window: Option<String>,
    max_depth: Option<u32>,
    max_elements: Option<u32>,
}

async fn guest_ui_tree<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestUiTreeArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = UiTreeRequest {
        window: args.window,
        max_depth: args.max_depth,
        max_elements: args.max_elements,
    };
    match client.guest_ui_tree(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestClipboardArgs {
    machine: String,
    action: ClipboardAction,
    text: Option<String>,
    paste: Option<bool>,
}

async fn guest_clipboard<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: GuestClipboardArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = ClipboardRequest {
        action: args.action,
        text: args.text,
        paste: args.paste,
    };
    match client.guest_clipboard(m.id, &req).await {
        Ok(resp) => CallToolResult::json(&resp),
        Err(e) => CallToolResult::from_client_error(&e),
    }
}
