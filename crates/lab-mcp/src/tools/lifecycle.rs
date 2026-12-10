//! VM lifecycle MCP tool handlers.

use lab_core::{
    CloneMachineRequest, CreateMachineRequest, CreateMachinesRequest, JobState, KeepRunningRequest,
    Resources, SetExpiryRequest, SizePreset,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::network::parse_network_condition_value;
use super::polling::{
    BootWaitOptions, emit_progress, finish_boot_job, finish_machine_job, poll_job,
};
use super::{
    DEFAULT_WAIT_SECS, MachineWaitArgs, check_create_prefix, default_true, parse_args,
    resolve_target_machine, wait_timeout,
};
use crate::McpConfig;
use crate::helpers::{
    ResizeSpec, default_size_for, resolve_image, resolve_profile, resolve_resize_request,
};
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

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

pub(super) async fn create_machine<T: ApiTransport + ?Sized>(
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

pub(super) async fn create_machines<T: ApiTransport + ?Sized>(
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

pub(super) async fn set_expiry<T: ApiTransport + ?Sized>(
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

pub(super) async fn keep_running<T: ApiTransport + ?Sized>(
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

pub(super) async fn start_machine<T: ApiTransport + ?Sized>(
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

pub(super) async fn stop_machine<T: ApiTransport + ?Sized>(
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

pub(super) async fn hibernate_machine<T: ApiTransport + ?Sized>(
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
    let job = match client.hibernate(m.id).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, true, progress).await
}

pub(super) async fn restart_machine<T: ApiTransport + ?Sized>(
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

pub(super) async fn resize_machine<T: ApiTransport + ?Sized>(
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloneMachineArgs {
    machine: String,
    name: String,
    snapshot: Option<String>,
    #[serde(default)]
    start: bool,
    notes: Option<String>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn clone_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: CloneMachineArgs = match parse_args(args) {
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
    let source = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = CloneMachineRequest {
        name: args.name,
        snapshot: args.snapshot,
        start: Some(args.start),
        notes: args.notes,
        expires_at: None,
    };
    let created = match client.clone_machine(source.id, &req).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    if !args.wait {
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

pub(super) async fn delete_machine<T: ApiTransport + ?Sized>(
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
