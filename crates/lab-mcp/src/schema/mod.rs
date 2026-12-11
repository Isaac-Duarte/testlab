//! Tool catalog, JSON Schema definitions, and scope mapping exposed by MCP (`tools/list`).

mod discovery;
mod guest;
mod lifecycle;
mod packs;
mod snapshots_and_net;

use lab_core::TokenScope;
use serde_json::{Value, json};

use crate::protocol::ToolDefinition;

pub(super) fn empty_object() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub(super) fn machine_prop() -> Value {
    json!({
        "type": "string",
        "description": "Machine name, UUID, or unique UUID prefix."
    })
}

pub(super) fn wait_prop() -> Value {
    json!({
        "type": "boolean",
        "default": true,
        "description": "Wait for the background job to finish before returning (default: true)."
    })
}

pub(super) fn timeout_prop(default_secs: u64) -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": 3600,
        "default": default_secs,
        "description": format!("Maximum seconds to wait when wait=true (default: {default_secs}, max: 3600).")
    })
}

/// Required [`TokenScope`] for a given MCP tool name, or `None` if unknown.
pub fn required_scope(tool_name: &str) -> Option<TokenScope> {
    match tool_name {
        // Discovery & Jobs + Read-only
        "host_capacity"
        | "list_nodes"
        | "list_catalog"
        | "list_images"
        | "list_packs"
        | "list_pack_profiles"
        | "list_runbooks"
        | "list_machines"
        | "get_machine"
        | "list_recordings"
        | "get_job"
        | "get_job_logs"
        | "wait_for_job"
        | "list_snapshots"
        | "get_network_options"
        | "guest_wait" => Some(TokenScope::Read),
        // VM Lifecycle, Snapshots, Base Images, Network Conditions, Job Cancel
        "create_machine"
        | "create_machines"
        | "start_machine"
        | "stop_machine"
        | "hibernate_machine"
        | "restart_machine"
        | "resize_machine"
        | "clone_machine"
        | "delete_machine"
        | "set_expiry"
        | "keep_running"
        | "cancel_job"
        | "create_snapshot"
        | "revert_snapshot"
        | "delete_snapshot"
        | "make_base_image"
        | "set_network_condition" => Some(TokenScope::Vm),
        // Software Packs & Standalone Runbooks
        "install_pack" | "uninstall_pack" | "check_pack_health" | "collect_pack_logs"
        | "run_pack_action" | "run_runbook" => Some(TokenScope::Packs),
        // Guest Inspection & Assertions
        "guest_exec" | "guest_screenshot" | "guest_push_file" | "guest_pull_file"
        | "guest_unlock" | "guest_send_keys" | "guest_mouse" | "guest_ui_tree"
        | "guest_clipboard" => Some(TokenScope::Guest),
        _ => None,
    }
}

/// Returns `true` for tools that can block for tens of seconds or minutes (jobs or guest exec)
/// and therefore benefit from SSE keep-alive streaming over Cloudflare Tunnel.
pub fn is_long_running_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "wait_for_job"
            | "create_machine"
            | "create_machines"
            | "start_machine"
            | "stop_machine"
            | "hibernate_machine"
            | "restart_machine"
            | "resize_machine"
            | "clone_machine"
            | "delete_machine"
            | "create_snapshot"
            | "revert_snapshot"
            | "delete_snapshot"
            | "make_base_image"
            | "install_pack"
            | "uninstall_pack"
            | "check_pack_health"
            | "collect_pack_logs"
            | "run_pack_action"
            | "run_runbook"
            | "guest_exec"
            | "guest_unlock"
            | "guest_wait"
            | "guest_ui_tree"
    )
}

/// Return tools filtered by `allowed_scopes` (or every tool when `allowed_scopes` is `None`).
pub fn tool_definitions_for(allowed_scopes: Option<&[TokenScope]>) -> Vec<ToolDefinition> {
    let all = tool_definitions();
    let Some(allowed) = allowed_scopes else {
        return all;
    };
    all.into_iter()
        .filter(|t| required_scope(t.name).is_some_and(|scope| allowed.contains(&scope)))
        .collect()
}

/// Return every tool advertised by the Testlab MCP server.
pub fn tool_definitions() -> Vec<ToolDefinition> {
    let mut defs = Vec::with_capacity(48);
    defs.extend(discovery::defs());
    defs.extend(lifecycle::defs());
    defs.extend(snapshots_and_net::defs());
    defs.extend(packs::defs());
    defs.extend(guest::defs());
    defs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_defined_tool_has_a_scope() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), 48);
        for d in &defs {
            assert!(
                required_scope(d.name).is_some(),
                "tool '{}' is missing a TokenScope mapping",
                d.name
            );
        }
        let read_only = tool_definitions_for(Some(&[TokenScope::Read]));
        assert_eq!(read_only.len(), 16);
        assert!(
            read_only
                .iter()
                .all(|t| required_scope(t.name) == Some(TokenScope::Read))
        );
    }
}
