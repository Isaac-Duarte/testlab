//! Selectable MCP tool surface profiles (`full`, `cua`, `infra`).
//!
//! Filtering `tools/list` by [`McpProfile`] reduces baseline prompt token overhead and improves
//! tool selection accuracy for specialized agents while keeping [`McpProfile::Full`] as the
//! backward-compatible default.

use lab_core::McpProfile;

/// Focused Computer-Use Agent tool surface (20 tools: machine lookup, snapshots, hybrid
/// exec/file transfer, vision/AX-tree observation, batched & direct input, HITL, secrets,
/// and trajectory audit).
pub const CUA_PROFILE_TOOLS: &[&str] = &[
    "list_machines",
    "get_machine",
    "create_snapshot",
    "revert_snapshot",
    "guest_unlock",
    "guest_exec",
    "guest_push_file",
    "guest_pull_file",
    "guest_screenshot",
    "guest_ui_tree",
    "guest_focus_window",
    "guest_act",
    "guest_mouse",
    "guest_send_keys",
    "guest_release_inputs",
    "guest_wait_for",
    "guest_type_secret",
    "guest_request_human",
    "guest_check_human",
    "get_trajectory",
];

/// Infrastructure and operations tool surface (discovery, jobs, VM lifecycle, snapshots,
/// base images, network conditions, software packs, runbooks, and guest-agent readiness).
pub const INFRA_PROFILE_TOOLS: &[&str] = &[
    // Discovery & jobs
    "host_capacity",
    "list_nodes",
    "get_node_metrics",
    "list_catalog",
    "list_images",
    "list_machines",
    "get_machine",
    "get_machine_metrics",
    "list_recordings",
    "get_job",
    "get_job_logs",
    "wait_for_job",
    // VM lifecycle
    "create_machine",
    "create_machines",
    "cancel_job",
    "set_expiry",
    "keep_running",
    "rename_machine",
    "start_machine",
    "stop_machine",
    "hibernate_machine",
    "restart_machine",
    "resize_machine",
    "clone_machine",
    "move_machine",
    "attach_media",
    "eject_media",
    "delete_machine",
    // Snapshots, base images & network
    "list_snapshots",
    "create_snapshot",
    "revert_snapshot",
    "delete_snapshot",
    "make_base_image",
    "delete_image",
    "get_network_options",
    "set_network_condition",
    "get_thermal_presets",
    "get_thermal_sensors",
    "set_thermal_sensors",
    "update_thermal_sensor",
    "get_battery_presets",
    "get_battery",
    "set_battery",
    "update_battery",
    "list_wifi_adapters",
    "get_wifi",
    "attach_wifi",
    "detach_wifi",
    // Software packs & runbooks
    "list_packs",
    "list_pack_profiles",
    "list_runbooks",
    "install_pack",
    "uninstall_pack",
    "check_pack_health",
    "collect_pack_logs",
    "run_pack_action",
    "run_runbook",
    // Readiness probe
    "guest_wait",
];

/// Returns `true` if `tool_name` should be advertised in `tools/list` under `profile`.
#[must_use]
pub fn tool_in_profile(profile: McpProfile, tool_name: &str) -> bool {
    match profile {
        McpProfile::Full => true,
        McpProfile::Cua => CUA_PROFILE_TOOLS.contains(&tool_name),
        McpProfile::Infra => INFRA_PROFILE_TOOLS.contains(&tool_name),
    }
}
