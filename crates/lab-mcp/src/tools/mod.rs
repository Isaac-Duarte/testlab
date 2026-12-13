//! MCP tool dispatch, scope/prefix/safety guardrails, job polling, and zip extraction.

mod create;
mod discovery;
mod guest_act;
mod guest_hitl;
mod guest_input;
mod guest_observe;
mod lifecycle;
mod network;
mod packs;
mod polling;
mod snapshots;

use std::time::Duration;

use lab_core::Machine;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

pub use packs::{ExtractedZip, ExtractedZipFile, extract_logs_zip};

use crate::McpConfig;
use crate::error::ClientError;
use crate::protocol::{CallToolResult, ProgressSink};
use crate::schema::required_scope;
use crate::transport::{ApiClient, ApiTransport};

pub(super) const DEFAULT_WAIT_SECS: u64 = 600;
const MAX_WAIT_SECS: u64 = 3600;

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
        "host_capacity" => discovery::host_capacity(client, args).await,
        "list_nodes" => discovery::list_nodes(client, args).await,
        "get_node_metrics" => discovery::get_node_metrics(client, args).await,
        "list_catalog" => discovery::list_catalog(client, args).await,
        "list_images" => discovery::list_images(client, args).await,
        "list_packs" => packs::list_packs(client, args).await,
        "list_pack_profiles" => packs::list_pack_profiles(client, args).await,
        "list_runbooks" => packs::list_runbooks(client, args).await,
        "list_machines" => discovery::list_machines(client, config, args).await,
        "get_machine" => discovery::get_machine(client, config, args).await,
        "get_machine_metrics" => discovery::get_machine_metrics(client, config, args).await,
        "list_recordings" => discovery::list_recordings(client, config, args).await,
        "get_job" => discovery::get_job(client, config, args).await,
        "get_job_logs" => discovery::get_job_logs(client, config, args).await,
        "wait_for_job" => discovery::wait_for_job(client, config, args, progress).await,
        "cancel_job" => discovery::cancel_job(client, config, args).await,
        // VM Lifecycle
        "create_machine" => create::create_machine(client, config, args, progress).await,
        "create_machines" => create::create_machines(client, config, args, progress).await,
        "start_machine" => lifecycle::start_machine(client, config, args, progress).await,
        "stop_machine" => lifecycle::stop_machine(client, config, args, progress).await,
        "hibernate_machine" => lifecycle::hibernate_machine(client, config, args, progress).await,
        "restart_machine" => lifecycle::restart_machine(client, config, args, progress).await,
        "resize_machine" => lifecycle::resize_machine(client, config, args, progress).await,
        "clone_machine" => lifecycle::clone_machine(client, config, args, progress).await,
        "move_machine" => lifecycle::move_machine(client, config, args, progress).await,
        "attach_media" => lifecycle::attach_media(client, config, args, progress).await,
        "eject_media" => lifecycle::eject_media(client, config, args).await,
        "delete_machine" => lifecycle::delete_machine(client, config, args, progress).await,
        "set_expiry" => lifecycle::set_expiry(client, config, args).await,
        "keep_running" => lifecycle::keep_running(client, config, args).await,
        "rename_machine" => lifecycle::rename_machine(client, config, args).await,
        // Snapshots & Base Images
        "list_snapshots" => snapshots::list_snapshots(client, config, args).await,
        "create_snapshot" => snapshots::create_snapshot(client, config, args, progress).await,
        "revert_snapshot" => snapshots::revert_snapshot(client, config, args, progress).await,
        "delete_snapshot" => snapshots::delete_snapshot(client, config, args, progress).await,
        "make_base_image" => snapshots::make_base_image(client, config, args, progress).await,
        "delete_image" => snapshots::delete_image(client, config, args).await,
        // Network Conditions
        "get_network_options" => network::get_network_options(client, args).await,
        "set_network_condition" => network::set_network_condition(client, config, args).await,
        // Software Packs & Standalone Runbooks
        "install_pack" => packs::install_pack(client, config, args, progress).await,
        "uninstall_pack" => packs::uninstall_pack(client, config, args, progress).await,
        "check_pack_health" => packs::check_pack_health(client, config, args, progress).await,
        "collect_pack_logs" => packs::collect_pack_logs(client, config, args, progress).await,
        "run_pack_action" => packs::run_pack_action(client, config, args, progress).await,
        "run_runbook" => packs::run_runbook(client, config, args, progress).await,
        // Guest Observation, Exec, Files, UI Tree, Wait, Trajectory
        "guest_wait" => guest_observe::guest_wait(client, config, args, progress).await,
        "guest_exec" => guest_observe::guest_exec(client, config, args, progress).await,
        "guest_screenshot" => guest_observe::guest_screenshot(client, config, args).await,
        "guest_push_file" => guest_observe::guest_push_file(client, config, args).await,
        "guest_pull_file" => guest_observe::guest_pull_file(client, config, args).await,
        "guest_ui_tree" => guest_observe::guest_ui_tree(client, config, args).await,
        "guest_focus_window" => guest_observe::guest_focus_window(client, config, args).await,
        "guest_wait_for" => guest_observe::guest_wait_for(client, config, args).await,
        "get_trajectory" => guest_observe::get_trajectory(client, config, args).await,
        // Guest Input & Clipboard
        "guest_unlock" => guest_input::guest_unlock(client, config, args, progress).await,
        "guest_send_keys" => guest_input::guest_send_keys(client, config, args).await,
        "guest_mouse" => guest_input::guest_mouse(client, config, args).await,
        "guest_release_inputs" => guest_input::guest_release_inputs(client, config, args).await,
        "guest_clipboard" => guest_input::guest_clipboard(client, config, args).await,
        // Batched Macro Execution
        "guest_act" => guest_act::guest_act(client, config, args).await,
        // HITL, Vault Secrets & Headless Recording
        "guest_request_human" => guest_hitl::guest_request_human(client, config, args).await,
        "guest_check_human" => guest_hitl::guest_check_human(client, config, args).await,
        "guest_type_secret" => guest_hitl::guest_type_secret(client, config, args).await,
        "guest_recording_start" => guest_hitl::guest_recording_start(client, config, args).await,
        "guest_recording_stop" => guest_hitl::guest_recording_stop(client, config, args).await,
        other => return DispatchOutcome::UnknownTool(other.to_owned()),
    };

    DispatchOutcome::Result(result)
}

pub(super) fn parse_args<T: DeserializeOwned>(args: Value) -> Result<T, CallToolResult> {
    serde_json::from_value(args)
        .map_err(|e| CallToolResult::error(format!("Invalid arguments: {e}")))
}

pub(super) fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, CallToolResult> {
    raw.trim().parse::<Uuid>().map_err(|_| {
        CallToolResult::error(format!("Invalid {field}: '{raw}' is not a valid UUID."))
    })
}

pub(super) fn wait_timeout(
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

pub(super) fn check_create_prefix(config: &McpConfig, name: &str) -> Result<(), CallToolResult> {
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

fn prefixed_uuid_not_found_or_refused(query: &str, prefix: &str) -> CallToolResult {
    CallToolResult::error(format!(
        "Refused or not found: target '{query}' was not found or is outside the allowed --prefix '{prefix}' \
         (this MCP server only operates on '{prefix}*' machines)."
    ))
}

/// Resolve a machine by name, UUID, or UUID prefix and enforce MCP safety guardrails:
/// imported machines are always refused, and when `prefix` is set the machine's name
/// must start with that prefix.
pub(super) async fn resolve_target_machine<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    query: &str,
) -> Result<Machine, CallToolResult> {
    if let Some(prefix) = config.prefix() {
        if !query.starts_with(prefix) && !looks_like_uuid_query(query) {
            return Err(CallToolResult::error(format!(
                "Refused: machine name '{query}' is outside the allowed --prefix '{prefix}' \
                 (this MCP server only operates on '{prefix}*' machines)."
            )));
        }
        let machine = if let Ok(id) = query.parse::<Uuid>() {
            match client.machine(id).await {
                Ok(m) => m,
                Err(ClientError::Api { status: 404, .. }) => {
                    return Err(prefixed_uuid_not_found_or_refused(query, prefix));
                }
                Err(e) => return Err(CallToolResult::from_client_error(&e)),
            }
        } else {
            // Restrict candidate list to in-prefix machines before matching so out-of-prefix
            // hex names cannot shadow in-prefix UUID prefixes and out-of-prefix UUID prefixes
            // cannot be distinguished from nonexistent ones.
            let mut list = client
                .machines(true)
                .await
                .map_err(|e| CallToolResult::from_client_error(&e))?;
            list.retain(|m| m.name.starts_with(prefix));
            match crate::helpers::resolve_machine(&list, query) {
                Ok(m) => m.clone(),
                Err(e) => {
                    if !query.starts_with(prefix)
                        && e.message().starts_with("There's no machine called")
                    {
                        return Err(prefixed_uuid_not_found_or_refused(query, prefix));
                    }
                    return Err(CallToolResult::from_client_error(&e));
                }
            }
        };
        // Enforce prefix BEFORE imported check so out-of-prefix imported machines never leak
        // their real name or UUID, and return the same message as a nonexistent UUID.
        if !machine.name.starts_with(prefix) {
            return Err(prefixed_uuid_not_found_or_refused(query, prefix));
        }
        if machine.imported {
            return Err(CallToolResult::error(format!(
                "Refused: '{}' ({}) is an imported machine and cannot be targeted through MCP.",
                machine.name, machine.id
            )));
        }
        return Ok(machine);
    }

    let machine = client
        .resolve(query)
        .await
        .map_err(|e| CallToolResult::from_client_error(&e))?;
    if machine.imported {
        return Err(CallToolResult::error(format!(
            "Refused: '{}' ({}) is an imported machine and cannot be targeted through MCP.",
            machine.name, machine.id
        )));
    }
    Ok(machine)
}

pub(super) fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EmptyArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MachineOnlyArgs {
    pub(super) machine: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MachineWaitArgs {
    pub(super) machine: String,
    #[serde(default = "default_true")]
    pub(super) wait: bool,
    pub(super) timeout_secs: Option<u64>,
}

/// Reject unknown JSON keys on a nested object against an explicit allowlist.
pub(super) fn reject_unknown_keys(
    context: &str,
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), CallToolResult> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(CallToolResult::error(format!(
                "Invalid arguments: unknown field '{key}' in {context}; expected one of: {}",
                allowed.join(", ")
            )));
        }
    }
    Ok(())
}

/// Validate that a raw JSON `settle` object contains only known `SettleOptions` fields.
pub(super) fn validate_settle_options_value(
    context: &str,
    val: &Value,
) -> Result<(), CallToolResult> {
    const ALLOWED: &[&str] = &[
        "grace_ms",
        "poll_ms",
        "stable_ms",
        "timeout_ms",
        "threshold",
    ];
    if let Some(obj) = val.as_object() {
        reject_unknown_keys(context, obj, ALLOWED)?;
    }
    Ok(())
}

/// Decode `bytes` as UTF-8 text when it contains no NUL bytes. If `was_truncated` is true and
/// the cut landed inside a multi-byte UTF-8 sequence, trims the trailing incomplete bytes.
pub(super) fn decode_utf8_prefix(bytes: &[u8], was_truncated: bool) -> Option<String> {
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
