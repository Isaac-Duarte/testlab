//! Snapshot, base-image, and network-condition MCP tool definitions.

use serde_json::json;

use super::{empty_object, machine_prop, timeout_prop, wait_prop};
use crate::protocol::{ToolAnnotations, ToolDefinition};

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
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
            annotations: ToolAnnotations::read_only("List Snapshots"),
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
            annotations: ToolAnnotations::write("Create Snapshot"),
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
            annotations: ToolAnnotations::destructive("Revert Snapshot"),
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
            annotations: ToolAnnotations::destructive("Delete Snapshot"),
        },
        ToolDefinition {
            name: "make_base_image",
            description: "Save a Windows or Linux machine as a reusable custom base image (generalized via Sysprep / cloud-init or copied as-is with mode='raw').",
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
                    "mode": {
                        "type": "string",
                        "enum": ["auto", "generalize", "raw"],
                        "default": "auto",
                        "description": "Preparation mode: 'auto' (default; generalizes catalog machines, copies ISO-booted/raw machines as-is), 'generalize' (Sysprep / cloud-init clean under a safety snapshot), or 'raw' (flatten disk as-is without generalization)."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(1800)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Make Base Image"),
        },
        ToolDefinition {
            name: "delete_image",
            description: "Permanently delete a custom base image (creator or admin). Refused for catalog images, pending images, or images still in use by any machine. Respects the configured --prefix when set.",
            input_schema: json!({
                "type": "object",
                "required": ["image"],
                "properties": {
                    "image": {
                        "type": "string",
                        "description": "Custom base image name, UUID, or unique UUID prefix."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::destructive("Delete Image"),
        },
        // ---- Network Conditions ----
        ToolDefinition {
            name: "get_network_options",
            description: "List supported slow-network presets, custom shaping bounds, cluster-wide availability, and per-node network condition capabilities.",
            input_schema: empty_object(),
            annotations: ToolAnnotations::read_only("Get Network Options"),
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
            annotations: ToolAnnotations::idempotent_write("Set Network Condition"),
        },
    ]
}
