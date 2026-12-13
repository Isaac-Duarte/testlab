//! Tool catalog, JSON Schema definitions, profile filtering, and scope mapping exposed by MCP (`tools/list`).

mod discovery;
mod guest_act;
mod guest_hitl;
mod guest_input;
mod guest_observe;
mod lifecycle;
mod packs;
mod snapshots_and_net;

use lab_core::{McpProfile, TokenScope};
use serde_json::{Value, json};

use crate::profiles::tool_in_profile;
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

pub(super) fn intent_prop() -> Value {
    json!({
        "type": "string",
        "maxLength": 500,
        "description": "Optional short narrative explaining why this step is being taken (recorded in trajectory logs; never include secrets)."
    })
}

pub(super) fn settle_options_schema() -> Value {
    json!({
        "type": "object",
        "description": "Optional worker-side visual-settle gating parameters.",
        "properties": {
            "grace_ms": { "type": "integer", "minimum": 0, "maximum": 10_000, "default": 100, "description": "Initial delay before first framebuffer diff poll (ms)." },
            "poll_ms": { "type": "integer", "minimum": 25, "maximum": 5_000, "default": 75, "description": "Interval between consecutive framebuffer polls (ms)." },
            "stable_ms": { "type": "integer", "minimum": 50, "maximum": 15_000, "default": 300, "description": "Consecutive quiet duration required to declare settled (ms)." },
            "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60_000, "default": 3_000, "description": "Maximum total settle wait cap (ms)." },
            "threshold": { "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.002, "description": "Changed-pixel fraction below which consecutive frames count as stable." }
        },
        "additionalProperties": false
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
        | "get_node_metrics"
        | "list_catalog"
        | "list_images"
        | "list_packs"
        | "list_pack_profiles"
        | "list_runbooks"
        | "list_machines"
        | "get_machine"
        | "get_machine_metrics"
        | "list_recordings"
        | "get_job"
        | "get_job_logs"
        | "wait_for_job"
        | "list_snapshots"
        | "get_network_options"
        | "guest_wait"
        | "get_trajectory" => Some(TokenScope::Read),
        // VM Lifecycle, Snapshots, Base Images, Network Conditions, Job Cancel
        "create_machine"
        | "create_machines"
        | "start_machine"
        | "stop_machine"
        | "hibernate_machine"
        | "restart_machine"
        | "resize_machine"
        | "clone_machine"
        | "move_machine"
        | "attach_media"
        | "eject_media"
        | "delete_machine"
        | "set_expiry"
        | "keep_running"
        | "rename_machine"
        | "cancel_job"
        | "create_snapshot"
        | "revert_snapshot"
        | "delete_snapshot"
        | "make_base_image"
        | "delete_image"
        | "set_network_condition" => Some(TokenScope::Vm),
        // Software Packs & Standalone Runbooks
        "install_pack" | "uninstall_pack" | "check_pack_health" | "collect_pack_logs"
        | "run_pack_action" | "run_runbook" => Some(TokenScope::Packs),
        // Guest Inspection, Computer-Use Input, HITL & Headless Recording
        "guest_exec"
        | "guest_screenshot"
        | "guest_push_file"
        | "guest_pull_file"
        | "guest_unlock"
        | "guest_send_keys"
        | "guest_mouse"
        | "guest_release_inputs"
        | "guest_ui_tree"
        | "guest_focus_window"
        | "guest_act"
        | "guest_wait_for"
        | "guest_clipboard"
        | "guest_request_human"
        | "guest_check_human"
        | "guest_type_secret"
        | "guest_recording_start"
        | "guest_recording_stop" => Some(TokenScope::Guest),
        _ => None,
    }
}

/// Returns `true` for tools that can block for tens of seconds or minutes (jobs, guest exec,
/// screenshots, visual settle macros, or condition waits) and therefore benefit from SSE
/// keep-alive streaming over Cloudflare Tunnel.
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
            | "move_machine"
            | "attach_media"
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
            | "guest_screenshot"
            | "guest_push_file"
            | "guest_pull_file"
            | "guest_unlock"
            | "guest_wait"
            | "guest_ui_tree"
            | "guest_act"
            | "guest_wait_for"
    )
}

/// Return tools filtered by `allowed_scopes` under [`McpProfile::Full`].
pub fn tool_definitions_for(allowed_scopes: Option<&[TokenScope]>) -> Vec<ToolDefinition> {
    tool_definitions_for_profile(allowed_scopes, McpProfile::Full)
}

/// Return tools filtered by both `profile` and `allowed_scopes`.
pub fn tool_definitions_for_profile(
    allowed_scopes: Option<&[TokenScope]>,
    profile: McpProfile,
) -> Vec<ToolDefinition> {
    tool_definitions()
        .into_iter()
        .filter(|t| tool_in_profile(profile, t.name))
        .filter(|t| {
            let Some(allowed) = allowed_scopes else {
                return true;
            };
            required_scope(t.name).is_some_and(|scope| allowed.contains(&scope))
        })
        .collect()
}

/// Return every tool advertised by the Testlab MCP server under [`McpProfile::Full`].
pub fn tool_definitions() -> Vec<ToolDefinition> {
    let mut defs = Vec::with_capacity(65);
    defs.extend(discovery::defs());
    defs.extend(lifecycle::defs());
    defs.extend(snapshots_and_net::defs());
    defs.extend(packs::defs());
    defs.extend(guest_observe::defs());
    defs.extend(guest_input::defs());
    defs.extend(guest_act::defs());
    defs.extend(guest_hitl::defs());
    defs
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::profiles::{CUA_PROFILE_TOOLS, INFRA_PROFILE_TOOLS};

    #[test]
    fn every_defined_tool_has_scope_unique_name_and_truthful_annotations() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), 65);

        let mut seen = HashSet::new();
        for d in &defs {
            assert!(seen.insert(d.name), "duplicate tool name '{}'", d.name);
            assert!(
                required_scope(d.name).is_some(),
                "tool '{}' is missing a TokenScope mapping",
                d.name
            );
            // Every tool must declare all 4 MCP annotation hints explicitly.
            assert!(
                d.annotations.title.is_some_and(|t| !t.is_empty()),
                "tool '{}' is missing annotations.title",
                d.name
            );
            assert!(
                d.annotations.read_only_hint.is_some(),
                "tool '{}' is missing annotations.readOnlyHint",
                d.name
            );
            assert!(
                d.annotations.destructive_hint.is_some(),
                "tool '{}' is missing annotations.destructiveHint",
                d.name
            );
            assert!(
                d.annotations.idempotent_hint.is_some(),
                "tool '{}' is missing annotations.idempotentHint",
                d.name
            );
            assert!(
                d.annotations.open_world_hint.is_some(),
                "tool '{}' is missing annotations.openWorldHint",
                d.name
            );

            // JSON Schema sanity: object schema with declared required properties.
            assert_eq!(d.input_schema["type"], "object", "{}", d.name);
            let props = d.input_schema["properties"].as_object().unwrap();
            if let Some(req) = d.input_schema.get("required").and_then(Value::as_array) {
                for field in req {
                    let key = field.as_str().unwrap();
                    assert!(
                        props.contains_key(key),
                        "tool '{}' requires undeclared property '{}'",
                        d.name,
                        key
                    );
                }
            }
        }

        // Only genuinely destructive ops may advertise destructiveHint: true.
        let destructive: HashSet<&str> = defs
            .iter()
            .filter(|d| d.annotations.destructive_hint == Some(true))
            .map(|d| d.name)
            .collect();
        assert_eq!(
            destructive,
            HashSet::from([
                "delete_machine",
                "delete_image",
                "revert_snapshot",
                "delete_snapshot",
                "uninstall_pack",
            ])
        );

        // Non-destructive CUA writes explicitly set destructiveHint: false.
        for name in [
            "guest_mouse",
            "guest_send_keys",
            "guest_ui_tree",
            "guest_act",
            "create_snapshot",
            "guest_type_secret",
            "guest_request_human",
        ] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            assert_eq!(
                def.annotations.destructive_hint,
                Some(false),
                "tool '{name}' must explicitly set destructiveHint: false"
            );
        }

        let read_only = tool_definitions_for(Some(&[TokenScope::Read]));
        assert_eq!(read_only.len(), 19);
        assert!(
            read_only
                .iter()
                .all(|t| required_scope(t.name) == Some(TokenScope::Read))
        );

        // Tools with guest/job side effects or 409 conflicts must not claim readOnlyHint or idempotentHint.
        for name in [
            "check_pack_health",
            "collect_pack_logs",
            "guest_clipboard",
            "guest_recording_start",
        ] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            assert_eq!(
                def.annotations.read_only_hint,
                Some(false),
                "tool '{name}' must not claim readOnlyHint: true"
            );
            assert_eq!(
                def.annotations.idempotent_hint,
                Some(false),
                "tool '{name}' must not claim idempotentHint: true"
            );
        }

        // list_packs / list_runbooks OS enums must match lab_core::OsFamily wire names.
        for name in ["list_packs", "list_runbooks"] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            let os_enum = def.input_schema["properties"]["os"]["enum"]
                .as_array()
                .unwrap();
            assert_eq!(
                os_enum,
                &[json!("windows"), json!("linux"), json!("mac_os")]
            );
            for v in os_enum {
                assert!(
                    serde_json::from_value::<lab_core::OsFamily>(v.clone()).is_ok(),
                    "tool '{name}' OS enum value {v} failed to deserialize as OsFamily"
                );
            }
        }

        // create_machine / create_machines network_condition.shaping must require delay_ms.
        for name in ["create_machine", "create_machines"] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            let nc_obj = &def.input_schema["properties"]["network_condition"]["oneOf"][1];
            assert_eq!(nc_obj["additionalProperties"], false, "{name}");
            let shaping = &nc_obj["properties"]["shaping"];
            assert_eq!(shaping["required"], json!(["delay_ms"]), "{name}");
            assert_eq!(shaping["additionalProperties"], false, "{name}");
        }

        // guest_request_human description must name the real JSON key 'id'.
        let hitl_def = defs
            .iter()
            .find(|d| d.name == "guest_request_human")
            .unwrap();
        assert!(
            hitl_def.description.contains("'id'"),
            "guest_request_human description should document JSON key 'id': {}",
            hitl_def.description
        );
    }

    #[test]
    fn mcp_profiles_filter_cleanly_and_reference_valid_tools() {
        let full = tool_definitions_for_profile(None, McpProfile::Full);
        let cua = tool_definitions_for_profile(None, McpProfile::Cua);
        let infra = tool_definitions_for_profile(None, McpProfile::Infra);

        let full_names: HashSet<&str> = full.iter().map(|d| d.name).collect();
        for &name in CUA_PROFILE_TOOLS {
            assert!(
                full_names.contains(name),
                "CUA profile references unknown tool '{name}'"
            );
        }
        for &name in INFRA_PROFILE_TOOLS {
            assert!(
                full_names.contains(name),
                "Infra profile references unknown tool '{name}'"
            );
        }

        assert_eq!(full.len(), 65);
        assert_eq!(cua.len(), CUA_PROFILE_TOOLS.len());
        assert!((16..=20).contains(&cua.len()), "cua len = {}", cua.len());
        assert_eq!(infra.len(), INFRA_PROFILE_TOOLS.len());

        // Cua excludes infra-only pack/node management tools and includes CUA core tools.
        assert!(cua.iter().any(|d| d.name == "guest_act"));
        assert!(cua.iter().any(|d| d.name == "guest_screenshot"));
        assert!(cua.iter().any(|d| d.name == "guest_ui_tree"));
        assert!(cua.iter().any(|d| d.name == "get_trajectory"));
        assert!(!cua.iter().any(|d| d.name == "list_nodes"));
        assert!(!cua.iter().any(|d| d.name == "install_pack"));

        // Infra includes lifecycle/packs/nodes/images/media and excludes interactive GUI tools.
        assert!(infra.iter().any(|d| d.name == "create_machine"));
        assert!(infra.iter().any(|d| d.name == "move_machine"));
        assert!(infra.iter().any(|d| d.name == "attach_media"));
        assert!(infra.iter().any(|d| d.name == "eject_media"));
        assert!(infra.iter().any(|d| d.name == "list_nodes"));
        assert!(infra.iter().any(|d| d.name == "get_node_metrics"));
        assert!(infra.iter().any(|d| d.name == "get_machine_metrics"));
        assert!(infra.iter().any(|d| d.name == "install_pack"));
        assert!(!infra.iter().any(|d| d.name == "guest_mouse"));
        assert!(!infra.iter().any(|d| d.name == "guest_act"));

        // Scope filtering composes cleanly with profile filtering.
        let cua_read_only =
            tool_definitions_for_profile(Some(&[TokenScope::Read]), McpProfile::Cua);
        let cua_read_names: HashSet<&str> = cua_read_only.iter().map(|d| d.name).collect();
        assert_eq!(
            cua_read_names,
            HashSet::from(["list_machines", "get_machine", "get_trajectory"])
        );
    }

    #[test]
    fn long_running_tools_include_cua_streaming_ops() {
        for name in [
            "guest_screenshot",
            "guest_push_file",
            "guest_pull_file",
            "guest_act",
            "guest_wait_for",
        ] {
            assert!(
                is_long_running_tool(name),
                "'{name}' must be classified as long-running for SSE keep-alive"
            );
        }
    }
}
