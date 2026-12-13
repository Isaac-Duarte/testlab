//! Discovery & job inspection MCP tool definitions.

use serde_json::json;

use super::{empty_object, machine_prop};
use crate::protocol::{ToolAnnotations, ToolDefinition};

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "host_capacity",
            description: "Inspect cluster storage locations and per-node compute capacity (RAM, disk, CPU, draining state, capabilities, cached images) before creating VMs.",
            input_schema: empty_object(),
            annotations: ToolAnnotations::read_only("Host Capacity"),
        },
        ToolDefinition {
            name: "list_nodes",
            description: "List enrolled compute nodes with online/offline status, arch, supported OS families, draining/schedulable flags, capabilities, version status, and live hardware capacity.",
            input_schema: empty_object(),
            annotations: ToolAnnotations::read_only("List Compute Nodes"),
        },
        ToolDefinition {
            name: "get_node_metrics",
            description: "Read recent time-series performance metrics (host CPU %, load average, RAM, disk, disk/network I/O throughput, running VMs, and WebSocket RTT) for a compute node.",
            input_schema: json!({
                "type": "object",
                "required": ["node_id"],
                "properties": {
                    "node_id": {
                        "type": "string",
                        "description": "Compute node id (see list_nodes)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 360,
                        "description": "Optional maximum number of most-recent telemetry points to return (1-360)."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Get Node Metrics"),
        },
        ToolDefinition {
            name: "list_catalog",
            description: "List available OS catalog entries (with readiness status) and VM size presets.",
            input_schema: empty_object(),
            annotations: ToolAnnotations::read_only("List OS Catalog"),
        },
        ToolDefinition {
            name: "list_images",
            description: "List installer ISOs, golden images, and reusable custom base images.",
            input_schema: empty_object(),
            annotations: ToolAnnotations::read_only("List Images"),
        },
        ToolDefinition {
            name: "list_machines",
            description: "List Testlab machines visible to you, optionally filtered by power state, compute node_id, group_id, tag, or ownership. When a machine prefix is configured, results are scoped to that prefix by default.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "state": {
                        "type": "string",
                        "enum": ["creating", "stopped", "starting", "running", "paused", "hibernated", "stopping", "deleting", "error", "unknown", "archived"],
                        "description": "Optional machine state filter."
                    },
                    "node_id": {
                        "type": "string",
                        "description": "Optional compute node id filter (see list_nodes)."
                    },
                    "group_id": {
                        "type": "string",
                        "description": "Optional group UUID filter."
                    },
                    "tag": {
                        "type": "string",
                        "description": "Optional machine tag filter (case-insensitive exact tag match)."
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
            annotations: ToolAnnotations::read_only("List Machines"),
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
            annotations: ToolAnnotations::read_only("Get Machine"),
        },
        ToolDefinition {
            name: "get_machine_metrics",
            description: "Read recent time-series performance metrics (guest CPU %, RAM usage, and actual host disk bytes) for a machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 360,
                        "description": "Optional maximum number of most-recent telemetry points to return (1-360)."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Get Machine Metrics"),
        },
        ToolDefinition {
            name: "list_recordings",
            description: "List recorded browser console sessions (.guac) for a machine (metadata only; playback requires a human browser session).",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("List Console Recordings"),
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
            annotations: ToolAnnotations::read_only("Get Job"),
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
            annotations: ToolAnnotations::read_only("Get Job Logs"),
        },
        ToolDefinition {
            name: "wait_for_job",
            description: "Poll a job for up to timeout_secs (default 600, max 3600) until it reaches a terminal state (succeeded, failed, or cancelled). Returns the final job and recent log lines, or if timeout_secs elapses while still running, returns timed_out=true with the current job status, progress, and recent logs so you can decide whether to continue waiting or cancel.",
            input_schema: json!({
                "type": "object",
                "required": ["job_id"],
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job UUID."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 3600,
                        "default": 600,
                        "description": "Maximum seconds to wait before returning (1-3600, default: 600). Choose a duration matching how long you want to wait (e.g. 30-60s for quick progress checks, 300-600s for machine setup, up to 3600s for long image builds)."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Wait For Job"),
        },
    ]
}
