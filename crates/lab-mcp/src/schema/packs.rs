//! Software packs & standalone runbook MCP tool definitions (§9.8).

use serde_json::json;

use super::{machine_prop, timeout_prop, wait_prop};
use crate::protocol::{ToolAnnotations, ToolDefinition};

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "list_packs",
            description: "List available software packs (slugs, IDs, supported OSes, parameter schemas, install options, and Day-2 actions; script bodies are redacted).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "os": {
                        "type": "string",
                        "enum": ["windows", "linux", "macos"],
                        "description": "Optional OS filter."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("List Software Packs"),
        },
        ToolDefinition {
            name: "list_pack_profiles",
            description: "List configured software pack profiles (names, IDs, pack IDs, non-secret parameter bindings, and whether secrets are configured).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pack": {
                        "type": "string",
                        "description": "Optional software pack slug, name, or UUID to filter profiles."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("List Pack Profiles"),
        },
        ToolDefinition {
            name: "list_runbooks",
            description: "List available standalone runbook scripts (slugs, IDs, supported OSes, and parameter schemas; script bodies are redacted).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "os": {
                        "type": "string",
                        "enum": ["windows", "linux", "macos"],
                        "description": "Optional OS filter."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("List Runbooks"),
        },
        ToolDefinition {
            name: "install_pack",
            description: "Install a software pack onto a running machine (taking an automatic safety snapshot when supported). Requires lab:packs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "pack"],
                "properties": {
                    "machine": machine_prop(),
                    "pack": {
                        "type": "string",
                        "description": "Software pack slug, name, or UUID."
                    },
                    "profile": {
                        "type": "string",
                        "description": "Optional pack profile name, UUID, or unique prefix (defaults to the pack's default or sole profile when applicable)."
                    },
                    "options": {
                        "type": "object",
                        "description": "Optional install-time option overrides (matching the pack's options schema)."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(900)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Install Software Pack"),
        },
        ToolDefinition {
            name: "uninstall_pack",
            description: "Uninstall a software pack from a running machine. Requires lab:packs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "pack"],
                "properties": {
                    "machine": machine_prop(),
                    "pack": {
                        "type": "string",
                        "description": "Software pack slug, name, or UUID."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::destructive("Uninstall Software Pack"),
        },
        ToolDefinition {
            name: "check_pack_health",
            description: "Check whether a software pack is installed and healthy on a machine. Set cached=true to inspect stored state without running the guest health script. Requires lab:packs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "pack"],
                "properties": {
                    "machine": machine_prop(),
                    "pack": {
                        "type": "string",
                        "description": "Software pack slug, name, or UUID."
                    },
                    "cached": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true, return stored machine-pack status without running a fresh guest check."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(120)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Check Pack Health"),
        },
        ToolDefinition {
            name: "collect_pack_logs",
            description: "Collect scrubbed diagnostic logs for a software pack from a running machine and return bounded text excerpts from the resulting zip bundle. Requires lab:packs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "pack"],
                "properties": {
                    "machine": machine_prop(),
                    "pack": {
                        "type": "string",
                        "description": "Software pack slug, name, or UUID."
                    },
                    "include_files": {
                        "type": "boolean",
                        "default": true,
                        "description": "If true (default), download the logs zip and return bounded text excerpts (64 KiB/file, 256 KiB total)."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(300)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Collect Pack Logs"),
        },
        ToolDefinition {
            name: "run_pack_action",
            description: "Execute a curated Day-2 operational action defined by an installed software pack on a running machine. Requires lab:packs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "pack", "action"],
                "properties": {
                    "machine": machine_prop(),
                    "pack": {
                        "type": "string",
                        "description": "Software pack slug, name, or UUID."
                    },
                    "action": {
                        "type": "string",
                        "description": "Day-2 action slug defined in the pack manifest."
                    },
                    "params": {
                        "type": "object",
                        "description": "Optional runtime parameter values for the action."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(300)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Run Pack Action"),
        },
        ToolDefinition {
            name: "run_runbook",
            description: "Execute a curated standalone runbook script on a running machine and return its scrubbed output, structured JSON result, and optional diagnostic bundle excerpts. Requires lab:packs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "runbook"],
                "properties": {
                    "machine": machine_prop(),
                    "runbook": {
                        "type": "string",
                        "description": "Runbook slug, name, or UUID."
                    },
                    "params": {
                        "type": "object",
                        "description": "Optional runtime parameter values for the runbook."
                    },
                    "include_bundle": {
                        "type": "boolean",
                        "default": true,
                        "description": "If true (default) and the runbook produces a bundle zip, extract bounded text excerpts."
                    },
                    "wait": wait_prop(),
                    "timeout_secs": timeout_prop(600)
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Run Runbook"),
        },
    ]
}
