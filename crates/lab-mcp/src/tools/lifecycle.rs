//! VM lifecycle MCP tool handlers (power, expiry, resize, clone, delete).

use lab_core::{
    AttachMediaRequest, CloneMachineRequest, EjectMediaRequest, ImageKind, JobState,
    KeepRunningRequest, MoveMachineRequest, SetExpiryRequest, SizePreset, UpdateMachineRequest,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::polling::{BootWaitOptions, finish_boot_job, finish_machine_job, poll_job};
use super::{
    DEFAULT_WAIT_SECS, MachineWaitArgs, check_create_prefix, default_true, parse_args,
    resolve_target_machine, wait_timeout,
};
use crate::McpConfig;
use crate::helpers::{ResizeSpec, resolve_image_by_kind, resolve_resize_request};
use crate::protocol::{CallToolResult, ProgressSink};
use crate::transport::{ApiClient, ApiTransport};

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
struct RenameMachineArgs {
    machine: String,
    name: String,
}

pub(super) async fn rename_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: RenameMachineArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let trimmed = args.name.trim();
    if trimmed.is_empty() {
        return CallToolResult::error("New machine name must not be empty.");
    }
    if let Err(r) = check_create_prefix(config, trimmed) {
        return r;
    }
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = UpdateMachineRequest {
        name: Some(trimmed.to_owned()),
        ..Default::default()
    };
    match client.update_machine(m.id, &req).await {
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
    from_snapshot: Option<String>,
    #[serde(default)]
    warm_checkpoint: bool,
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
        warm_checkpoint: args.warm_checkpoint,
        from_snapshot: args.from_snapshot,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveMachineArgs {
    machine: String,
    target_node_id: String,
    keep_running: Option<bool>,
    force_break_isolated: Option<bool>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn move_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: MoveMachineArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let target_node_id = args.target_node_id.trim();
    if target_node_id.is_empty() {
        return CallToolResult::error("target_node_id must not be empty.");
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = MoveMachineRequest {
        target_node_id: target_node_id.to_owned(),
        keep_running: args.keep_running,
        force_break_isolated: args.force_break_isolated,
    };
    let job = match client.move_machine(m.id, &req).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, true, progress).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachMediaArgs {
    machine: String,
    image: String,
    target_dev: Option<String>,
    #[serde(default = "default_true")]
    wait: bool,
    timeout_secs: Option<u64>,
}

pub(super) async fn attach_media<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
    progress: Option<&ProgressSink>,
) -> CallToolResult {
    let args: AttachMediaArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let query = args.image.trim();
    if query.is_empty() {
        return CallToolResult::error("image must not be empty.");
    }
    let timeout = match wait_timeout(config, args.timeout_secs, DEFAULT_WAIT_SECS) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let images = match client.images().await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let iso = match resolve_image_by_kind(&images, query, ImageKind::Iso) {
        Ok(i) => i,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    let req = AttachMediaRequest {
        image_id: iso.id,
        target_dev: args
            .target_dev
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    let job = match client.attach_media(m.id, &req).await {
        Ok(v) => v,
        Err(e) => return CallToolResult::from_client_error(&e),
    };
    finish_machine_job(client, m.id, job, args.wait, timeout, true, progress).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EjectMediaArgs {
    machine: String,
    target_dev: Option<String>,
}

pub(super) async fn eject_media<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> CallToolResult {
    let args: EjectMediaArgs = match parse_args(args) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let m = match resolve_target_machine(client, config, &args.machine).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let req = EjectMediaRequest {
        target_dev: args
            .target_dev
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    };
    match client.eject_media(m.id, &req).await {
        Ok(machine) => CallToolResult::json(&machine),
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
