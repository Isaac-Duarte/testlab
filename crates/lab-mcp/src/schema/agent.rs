//! ControlUp agent lifecycle MCP tool definitions.

use serde_json::json;

use super::{machine_prop, timeout_prop, wait_prop};
use crate::protocol::ToolDefinition;

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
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
    ]
}
