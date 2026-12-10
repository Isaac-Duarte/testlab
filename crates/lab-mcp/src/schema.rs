//! Tool catalog, JSON Schema definitions, and scope mapping exposed by MCP (`tools/list`).

use lab_core::TokenScope;
use serde_json::{Value, json};

use super::protocol::ToolDefinition;

fn empty_object() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn machine_prop() -> Value {
    json!({
        "type": "string",
        "description": "Machine name, UUID, or unique UUID prefix."
    })
}

fn wait_prop() -> Value {
    json!({
        "type": "boolean",
        "default": true,
        "description": "Wait for the background job to finish before returning (default: true)."
    })
}

fn timeout_prop(default_secs: u64) -> Value {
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
        | "list_catalog"
        | "list_images"
        | "list_agent_profiles"
        | "list_machines"
        | "get_machine"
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
        | "restart_machine"
        | "resize_machine"
        | "delete_machine"
        | "set_expiry"
        | "keep_running"
        | "cancel_job"
        | "create_snapshot"
        | "revert_snapshot"
        | "delete_snapshot"
        | "make_base_image"
        | "set_network_condition" => Some(TokenScope::Vm),
        // ControlUp Agent E2E
        "install_agent" | "check_agent_status" | "collect_agent_logs" | "uninstall_agent" => {
            Some(TokenScope::Agent)
        }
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
            | "restart_machine"
            | "resize_machine"
            | "delete_machine"
            | "create_snapshot"
            | "revert_snapshot"
            | "delete_snapshot"
            | "make_base_image"
            | "install_agent"
            | "check_agent_status"
            | "collect_agent_logs"
            | "uninstall_agent"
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
    vec![
        // ---- Discovery & Jobs ----
        ToolDefinition {
            name: "host_capacity",
            description: "Inspect host CPU, RAM, disk, and storage capacity before creating VMs.",
            input_schema: empty_object(),
        },
        ToolDefinition {
            name: "list_catalog",
            description: "List available OS catalog entries (with readiness status) and VM size presets.",
            input_schema: empty_object(),
        },
        ToolDefinition {
            name: "list_images",
            description: "List installer ISOs, golden images, and reusable custom base images.",
            input_schema: empty_object(),
        },
        ToolDefinition {
            name: "list_agent_profiles",
            description: "List configured ControlUp agent profiles (names, IDs, and per-OS install methods).",
            input_schema: empty_object(),
        },
        ToolDefinition {
            name: "list_machines",
            description: "List Testlab machines, optionally filtered by power state or ownership. When a machine prefix is configured, results are scoped to that prefix by default.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "state": {
                        "type": "string",
                        "enum": ["creating", "stopped", "starting", "running", "paused", "stopping", "deleting", "error", "unknown", "archived"],
                        "description": "Optional machine state filter."
                    },
                    "mine_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true, return only machines owned by the authenticated caller."
                    },
                    "in_prefix_only": {
                        "type": "boolean",
                        "default": true,
                        "description": "When a machine prefix is set, only return machines whose names start with the prefix (default: true). Set false for read-only visibility of all machines (ignored when the server enforces prefix isolation)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "get_machine",
            description: "Get full details for one machine, including its snapshots and recent jobs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop()
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "get_job",
            description: "Get the current state, progress, and error details of a background job.",
            input_schema: json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job UUID."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "get_job_logs",
            description: "Read recent log lines for a job (oldest first).",
            input_schema: json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job UUID."
                    },
                    "tail": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 200,
                        "description": "Maximum number of most-recent log lines to return (1-1000, default: 200)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "wait_for_job",
            description: "Poll a job until it reaches a terminal state (succeeded, failed, or cancelled) and return the final job plus recent log lines.",
            input_schema: json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job UUID."
                    },
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        // ---- VM Lifecycle ----
        ToolDefinition {
            name: "create_machine",
            description: "Create a new VM from an OS catalog entry or custom base image. Respects the configured machine prefix when set.",
            input_schema: json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Machine name (letters, digits, '.', '_', '-'; max 48 chars). Must start with the configured prefix if set."
                    },
                    "os_variant": {
                        "type": "string",
                        "description": "OS catalog id (e.g. 'ubuntu-24.04-server', 'win11-24h2'). Required unless base_image_id is provided."
                    },
                    "base_image_id": {
                        "type": "string",
                        "description": "Optional custom base image name, UUID, or unique id prefix to clone instead of the catalog image."
                    },
                    "size": {
                        "type": "string",
                        "enum": ["small", "medium", "large", "custom"],
                        "description": "Size preset ('small', 'medium', 'large', or 'custom'). When omitted, automatically picks the smallest preset that satisfies the OS minimum (e.g. 'small' for Ubuntu Server/Windows, 'medium' for Ubuntu Desktop)."
                    },
                    "vcpus": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Custom vCPU count (requires memory_mib and disk_gib)."
                    },
                    "memory_mib": {
                        "type": "integer",
                        "minimum": 512,
                        "description": "Custom memory in MiB (requires vcpus and disk_gib)."
                    },
                    "disk_gib": {
                        "type": "integer",
                        "minimum": 8,
                        "description": "Custom disk size in GiB (requires vcpus and memory_mib)."
                    },
                    "agent_profile_id": {
                        "type": "string",
                        "description": "Optional ControlUp agent profile UUID, prefix, or name to install automatically after creation."
                    },
                    "take_clean_snapshot": {
                        "type": "boolean",
                        "default": true,
                        "description": "Take a 'clean' snapshot once initial setup finishes (default: true)."
                    },
                    "expires_in_days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 365,
                        "description": "Auto-delete the machine after this many days (1-365)."
                    },
                    "network_condition": {
                        "description": "Optional initial network condition applied after setup: either a mode/preset string ('normal', 'offline', 'isolated', 'slow_wan', etc.) or a NetworkCondition object.",
                        "oneOf": [
                            { "type": "string" },
                            {
                                "type": "object",
                                "required": ["mode"],
                                "properties": {
                                    "mode": { "type": "string", "enum": ["normal", "offline", "isolated", "slow"] },
                                    "group": { "type": "string" },
                                    "preset": { "type": "string" },
                                    "shaping": {
                                        "type": "object",
                                        "properties": {
                                            "delay_ms": { "type": "integer", "minimum": 0 },
                                            "jitter_ms": { "type": "integer", "minimum": 0 },
                                            "loss_pct": { "type": "number", "minimum": 0 },
                                            "rate_kbit": { "type": "integer", "minimum": 1 }
                                        }
                                    }
                                }
                            }
                        ]
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "create_machines",
            description: "Create a batch of 2-10 machines with identical OS, size, agent, and network choices (named <name>-1 through <name>-<count>). Quota and host RAM are checked up front for all machines.",
            input_schema: json!({
                "type": "object",
                "required": ["name", "count"],
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Base machine name; machines are created as <name>-1 through <name>-<count>. Must start with --prefix if configured."
                    },
                    "count": {
                        "type": "integer",
                        "minimum": 2,
                        "maximum": 10,
                        "description": "Number of machines to create (2-10)."
                    },
                    "os_variant": {
                        "type": "string",
                        "description": "Catalog OS id (e.g. 'ubuntu-24.04-server', 'win11-24h2'). Optional when base_image_id is provided."
                    },
                    "base_image_id": {
                        "type": "string",
                        "description": "Custom base image UUID, prefix, or name to clone instead of the catalog image."
                    },
                    "size": {
                        "type": "string",
                        "enum": ["small", "medium", "large", "custom"],
                        "description": "Size preset ('small', 'medium', 'large', or 'custom'). Defaults to the smallest preset fitting the OS."
                    },
                    "vcpus": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Custom vCPU count (requires memory_mib and disk_gib)."
                    },
                    "memory_mib": {
                        "type": "integer",
                        "minimum": 512,
                        "description": "Custom memory in MiB (requires vcpus and disk_gib)."
                    },
                    "disk_gib": {
                        "type": "integer",
                        "minimum": 8,
                        "description": "Custom disk size in GiB (requires vcpus and memory_mib)."
                    },
                    "agent_profile_id": {
                        "type": "string",
                        "description": "Optional ControlUp agent profile UUID, prefix, or name to install automatically after creation."
                    },
                    "take_clean_snapshot": {
                        "type": "boolean",
                        "default": true,
                        "description": "Take a 'clean' snapshot once initial setup finishes (default: true)."
                    },
                    "expires_in_days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 365,
                        "description": "Auto-delete the machines after this many days (1-365)."
                    },
                    "network_condition": {
                        "description": "Optional initial network condition applied after setup: either a mode/preset string or a NetworkCondition object.",
                        "oneOf": [
                            { "type": "string" },
                            {
                                "type": "object",
                                "required": ["mode"],
                                "properties": {
                                    "mode": { "type": "string", "enum": ["normal", "offline", "isolated", "slow"] },
                                    "group": { "type": "string" },
                                    "preset": { "type": "string" },
                                    "shaping": {
                                        "type": "object",
                                        "properties": {
                                            "delay_ms": { "type": "integer", "minimum": 0 },
                                            "jitter_ms": { "type": "integer", "minimum": 0 },
                                            "loss_pct": { "type": "number", "minimum": 0 },
                                            "rate_kbit": { "type": "integer", "minimum": 1 }
                                        }
                                    }
                                }
                            }
                        ]
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "cancel_job",
            description: "Request cancellation of a queued or running background job (clone, build, agent install, etc.).",
            input_schema: json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job UUID to cancel."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "set_expiry",
            description: "Set or clear a machine's automatic deletion date (1-365 days from now, or never=true to keep indefinitely).",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "expires_in_days": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 365,
                        "description": "Days from now until automatic deletion (1-365; mutually exclusive with never=true)."
                    },
                    "never": {
                        "type": "boolean",
                        "default": false,
                        "description": "Clear automatic deletion so the machine is kept until deleted manually."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "keep_running",
            description: "Toggle keep-running protection against idle auto-stop on a machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "keep_running"],
                "properties": {
                    "machine": machine_prop(),
                    "keep_running": {
                        "type": "boolean",
                        "description": "true to prevent idle auto-stop, false to re-enable normal idle auto-stop."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "start_machine",
            description: "Start a stopped machine, optionally waiting until the QEMU guest agent responds.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "wait_for_guest": {
                        "type": "boolean",
                        "default": false,
                        "description": "After the start job completes, also wait until the QEMU guest agent answers guest-ping (requires wait=true)."
                    },
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "stop_machine",
            description: "Shut down a running machine (graceful by default, or immediate power-off with force=true).",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "force": {
                        "type": "boolean",
                        "default": false,
                        "description": "Power off immediately instead of requesting a graceful OS shutdown."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "restart_machine",
            description: "Reboot a running machine, optionally waiting for the guest agent to drop and come back after reboot.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "wait_for_guest": {
                        "type": "boolean",
                        "default": false,
                        "description": "After rebooting, wait for the QEMU guest agent to disconnect and respond again (requires wait=true)."
                    },
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "resize_machine",
            description: "Change a machine's vCPU count, memory, and/or disk size (disk is grow-only). The machine must be stopped unless restart=true.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "size": {
                        "type": "string",
                        "enum": ["small", "medium", "large"],
                        "description": "Optional size preset ('small', 'medium', or 'large'). Preserves the machine's current disk size if the preset's disk is smaller. Individual vcpus/memory_mib/disk_gib fields override the preset."
                    },
                    "vcpus": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 64,
                        "description": "New virtual CPU count (1-64). Overrides size preset if both given."
                    },
                    "memory_mib": {
                        "type": "integer",
                        "minimum": 512,
                        "maximum": 262_144,
                        "description": "New memory allocation in MiB (512-262144). Overrides size preset if both given."
                    },
                    "disk_gib": {
                        "type": "integer",
                        "minimum": 8,
                        "description": "New virtual disk size in GiB (grow-only; shrinking is refused). Overrides size preset if both given."
                    },
                    "restart": {
                        "type": "boolean",
                        "default": false,
                        "description": "If the machine is running, stop it first, apply the new size, and start it again (default: false)."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "delete_machine",
            description: "Permanently delete a machine along with its disks and snapshots.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        // ---- Snapshots & Base Images ----
        ToolDefinition {
            name: "list_snapshots",
            description: "List all snapshots of a machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop()
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "create_snapshot",
            description: "Take a named snapshot of a machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "name"],
                "properties": {
                    "machine": machine_prop(),
                    "name": {
                        "type": "string",
                        "description": "Snapshot name (letters, digits, '.', '_', '-'; max 64 chars)."
                    },
                    "description": {
                        "type": "string",
                        "default": "",
                        "description": "Optional snapshot description."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "revert_snapshot",
            description: "Revert a machine to an existing snapshot. Optionally save the current state into a new snapshot first via keep_current_as.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "snapshot"],
                "properties": {
                    "machine": machine_prop(),
                    "snapshot": {
                        "type": "string",
                        "description": "Target snapshot name to revert to."
                    },
                    "keep_current_as": {
                        "type": "string",
                        "description": "Optional snapshot name to save the machine's current state before reverting."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "delete_snapshot",
            description: "Delete a snapshot from a machine (the 'clean' snapshot cannot be deleted).",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "snapshot"],
                "properties": {
                    "machine": machine_prop(),
                    "snapshot": {
                        "type": "string",
                        "description": "Snapshot name to delete."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "make_base_image",
            description: "Generalize a Windows or Linux machine (sysprep / cloud-init under a safety snapshot) into a reusable custom base image.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "name"],
                "properties": {
                    "machine": machine_prop(),
                    "name": {
                        "type": "string",
                        "description": "Display name for the new base image."
                    },
                    "description": {
                        "type": "string",
                        "default": "",
                        "description": "Optional description for the base image."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(1800)
                },
                "additionalProperties": false
            }),
        },
        // ---- Network Conditions ----
        ToolDefinition {
            name: "get_network_options",
            description: "List supported slow-network presets, custom shaping bounds, and host network condition capabilities.",
            input_schema: empty_object(),
        },
        ToolDefinition {
            name: "set_network_condition",
            description: "Change a machine's network condition live (normal, offline, isolated, or slow preset/custom shaping).",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "mode"],
                "properties": {
                    "machine": machine_prop(),
                    "mode": {
                        "type": "string",
                        "enum": ["normal", "offline", "isolated", "slow"],
                        "description": "Network mode."
                    },
                    "group": {
                        "type": "string",
                        "description": "Isolation group name (only valid with mode='isolated')."
                    },
                    "preset": {
                        "type": "string",
                        "description": "Slow-network preset id such as 'slow_wan', 'lossy', 'satellite', 'mobile_3g' (only valid with mode='slow', mutually exclusive with custom shaping fields)."
                    },
                    "latency_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Added round-trip latency in ms (only valid with mode='slow' without preset)."
                    },
                    "jitter_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Latency jitter in ms (only valid with mode='slow' without preset)."
                    },
                    "loss_pct": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Packet loss percentage (only valid with mode='slow' without preset)."
                    },
                    "rate_kbit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Bandwidth cap each way in kbit/s (only valid with mode='slow' without preset)."
                    }
                },
                "additionalProperties": false
            }),
        },
        // ---- ControlUp Agent E2E ----
        ToolDefinition {
            name: "install_agent",
            description: "Install the ControlUp agent onto a running machine using an agent profile (takes a 'before-agent' snapshot first).",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "profile_id"],
                "properties": {
                    "machine": machine_prop(),
                    "profile_id": {
                        "type": "string",
                        "description": "Agent profile UUID, unique UUID prefix, or profile name."
                    },
                    "start_on_first_boot": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true, configure the agent to register on next boot rather than immediately (for base image prep)."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "check_agent_status",
            description: "Actively probe the ControlUp agent inside a running machine and return its status, version, and services.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "collect_agent_logs",
            description: "Collect scrubbed ControlUp installer and agent logs from a machine, extract UTF-8 text files from the zip, and return their contents.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600),
                    "max_file_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 262_144,
                        "default": 65_536,
                        "description": "Maximum UTF-8 bytes returned per extracted log file (default: 65536; total response capped at 256 KiB)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "uninstall_agent",
            description: "Uninstall the ControlUp agent from a running machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
        },
        // ---- Guest Inspection & Assertions ----
        ToolDefinition {
            name: "guest_wait",
            description: "Wait until a running machine's QEMU guest agent answers guest-ping (read-only readiness probe). Set wait_for_reboot=true after initiating a reboot to wait for the agent to drop and come back.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 600,
                        "default": 120,
                        "description": "Maximum seconds to wait for the guest agent to respond (1-600, default: 120)."
                    },
                    "wait_for_reboot": {
                        "type": "boolean",
                        "default": false,
                        "description": "Wait up to 25s for the guest agent to go away first (reboot in progress), then wait until it responds again."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_exec",
            description: "Execute a command inside a running guest via the QEMU guest agent and return exit_code, stdout, stderr, and truncated. Supports explicit shell ('powershell', 'cmd', 'sh', or boolean) and interactive desktop execution (interactive=true).",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "command"],
                "properties": {
                    "machine": machine_prop(),
                    "command": {
                        "type": "string",
                        "description": "Shell command string (when shell is enabled) or executable path (when shell=false)."
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "default": [],
                        "description": "Direct executable arguments (used when shell=false)."
                    },
                    "shell": {
                        "oneOf": [
                            { "type": "boolean" },
                            { "type": "string", "enum": ["powershell", "cmd", "sh"] }
                        ],
                        "default": true,
                        "description": "Shell mode: true (default: sh on Linux, PowerShell with clean stderr on Windows), false (direct argv), or explicit 'powershell', 'cmd', or 'sh'."
                    },
                    "interactive": {
                        "type": "boolean",
                        "default": false,
                        "description": "Run inside the active logged-in desktop session (e.g. labadmin) instead of the background service session (SYSTEM/root). Requires an unlocked desktop (call guest_unlock first)."
                    },
                    "wait_for_guest": {
                        "type": "boolean",
                        "default": false,
                        "description": "Wait until the QEMU guest agent answers guest-ping before executing the command."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 600,
                        "default": 60,
                        "description": "Command timeout in seconds (1-600, default: 60)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_screenshot",
            description: "Capture a live PNG screenshot of a running guest's display and return it as an MCP image content block. Supports optional cropping (`region`) and full-screen pixel coordinate grid overlay (`grid=true`) for precise `guest_mouse` targeting.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "grid": {
                        "type": "boolean",
                        "default": false,
                        "description": "Overlay 50px/100px alignment grid lines with full-screen pixel coordinate labels."
                    },
                    "region": {
                        "type": "object",
                        "required": ["x", "y", "width", "height"],
                        "properties": {
                            "x": { "type": "integer", "minimum": 0, "description": "Crop left edge in full-screen pixels." },
                            "y": { "type": "integer", "minimum": 0, "description": "Crop top edge in full-screen pixels." },
                            "width": { "type": "integer", "minimum": 1, "description": "Crop width in pixels." },
                            "height": { "type": "integer", "minimum": 1, "description": "Crop height in pixels." }
                        },
                        "additionalProperties": false,
                        "description": "Optional crop rectangle in full-screen pixel coordinates."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_push_file",
            description: "Write a file inside a running guest. Supply exactly one of 'content' (UTF-8 text) or 'content_base64'.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "path"],
                "properties": {
                    "machine": machine_prop(),
                    "path": {
                        "type": "string",
                        "description": "Absolute destination file path inside the guest."
                    },
                    "content": {
                        "type": "string",
                        "description": "UTF-8 text content to write (mutually exclusive with content_base64)."
                    },
                    "content_base64": {
                        "type": "string",
                        "description": "Standard base64-encoded binary content to write (mutually exclusive with content)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_pull_file",
            description: "Read a file from a running guest, returning UTF-8 text (when as_text=true and valid UTF-8) or base64.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "path"],
                "properties": {
                    "machine": machine_prop(),
                    "path": {
                        "type": "string",
                        "description": "Absolute source file path inside the guest."
                    },
                    "as_text": {
                        "type": "boolean",
                        "default": true,
                        "description": "Decode as UTF-8 text when valid (default: true); falls back to base64 if binary or false."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 16_777_216,
                        "description": "Maximum bytes to read from the guest (default 4 MiB, max 16 MiB)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_unlock",
            description: "Unlock or sign into a running guest's graphical console desktop server-side (reattaching disconnected Windows sessions or signing in via virtual keyboard without exposing credentials) so guest_screenshot shows the desktop.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop()
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_send_keys",
            description: "Send named keyboard chords (e.g. 'Enter', 'Escape', 'Ctrl+Alt+Delete', 'Win+R', 'Alt+F4') and/or printable ASCII text to a running guest's console virtual keyboard.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "keys": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 64,
                        "default": [],
                        "description": "Named keys or '+'-joined chords to press in order (e.g. ['Win+R'], ['Ctrl+Alt+Delete'], ['Enter'])."
                    },
                    "text": {
                        "type": "string",
                        "maxLength": 256,
                        "description": "Printable US-ASCII text (plus \\n and \\t) to type after keys."
                    },
                    "delay_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 500,
                        "default": 40,
                        "description": "Milliseconds between keyboard events (0-500, default: 40)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_mouse",
            description: "Send pointer actions (click, double_click, right_click, middle_click, move, drag, scroll) in native framebuffer pixel coordinates to a running guest's virtual USB tablet. Use the width/height reported by guest_screenshot.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "action", "x", "y"],
                "properties": {
                    "machine": machine_prop(),
                    "action": {
                        "type": "string",
                        "enum": ["click", "double_click", "right_click", "middle_click", "move", "drag", "scroll"],
                        "description": "Pointer action to perform at (x, y)."
                    },
                    "x": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target X coordinate in framebuffer pixels (0..screen_width)."
                    },
                    "y": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target Y coordinate in framebuffer pixels (0..screen_height)."
                    },
                    "to_x": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Destination X coordinate in pixels (required when action='drag')."
                    },
                    "to_y": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Destination Y coordinate in pixels (required when action='drag')."
                    },
                    "scroll_delta": {
                        "type": "integer",
                        "minimum": -20,
                        "maximum": 20,
                        "description": "Scroll wheel ticks (positive = up, negative = down, non-zero; required when action='scroll')."
                    },
                    "screen_width": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional framebuffer width in pixels (omit along with screen_height to auto-detect from the display)."
                    },
                    "screen_height": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional framebuffer height in pixels (omit along with screen_width to auto-detect from the display)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_ui_tree",
            description: "Inspect visible desktop windows and interactive UI elements (buttons, inputs, menus, checkboxes, etc.) with exact framebuffer bounding boxes and click centers (center_x, center_y) ready for guest_mouse. Requires an unlocked desktop (call guest_unlock first).",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "window": {
                        "type": "string",
                        "description": "Optional case-insensitive window title substring filter."
                    },
                    "max_depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 6,
                        "default": 3,
                        "description": "Maximum UI tree traversal depth (1-6, default: 3)."
                    },
                    "max_elements": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "default": 150,
                        "description": "Maximum interactive UI elements to return (1-500, default: 150)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "guest_clipboard",
            description: "Read ('get') or write ('set', max 64 KiB UTF-8) the active guest desktop clipboard, optionally sending Ctrl+V (paste=true) after writing. Clipboard contents are never logged.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "action"],
                "properties": {
                    "machine": machine_prop(),
                    "action": {
                        "type": "string",
                        "enum": ["get", "set"],
                        "description": "Whether to read ('get') or write ('set') the clipboard."
                    },
                    "text": {
                        "type": "string",
                        "description": "UTF-8 text to write to the clipboard (required when action='set', max 64 KiB)."
                    },
                    "paste": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true with action='set', send Ctrl+V after writing the clipboard."
                    }
                },
                "additionalProperties": false
            }),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_defined_tool_has_a_scope() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), 40);
        for d in &defs {
            assert!(
                required_scope(d.name).is_some(),
                "tool '{}' is missing a TokenScope mapping",
                d.name
            );
        }
        let read_only = tool_definitions_for(Some(&[TokenScope::Read]));
        assert_eq!(read_only.len(), 12);
        assert!(
            read_only
                .iter()
                .all(|t| required_scope(t.name) == Some(TokenScope::Read))
        );
    }
}
