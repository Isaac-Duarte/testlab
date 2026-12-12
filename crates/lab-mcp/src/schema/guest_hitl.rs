//! Human-in-the-loop (HITL) approval gates, vault-backed secret typing, and headless recording
//! MCP tool definitions.

use serde_json::json;

use super::{intent_prop, machine_prop};
use crate::protocol::{ToolAnnotations, ToolDefinition};

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "guest_request_human",
            description: "Pause agent input on a machine and open a human-in-the-loop (HITL) takeover or approval request (e.g. for 2FA, CAPTCHA, or irreversible actions). Returns a pollable approval id ('id' in structuredContent; pass as approval_id to guest_check_human) and human web UI deep-link (/machines/{id}); poll guest_check_human until approved.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "reason"],
                "properties": {
                    "machine": machine_prop(),
                    "reason": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 500,
                        "description": "Why human assistance or approval is needed (e.g. 'MFA prompt', 'CAPTCHA challenge')."
                    },
                    "action_summary": {
                        "type": "string",
                        "maxLength": 500,
                        "description": "Optional concise summary of the gated action awaiting human approval."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Request Human Takeover"),
        },
        ToolDefinition {
            name: "guest_check_human",
            description: "Poll the status of a human-in-the-loop (HITL) approval request by approval_id ('pending', 'approved', 'denied', or 'expired').",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "approval_id"],
                "properties": {
                    "machine": machine_prop(),
                    "approval_id": {
                        "type": "string",
                        "description": "Approval UUID returned by guest_request_human."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Check Human Approval"),
        },
        ToolDefinition {
            name: "guest_type_secret",
            description: "Inject an admin-managed vault/pack/runbook secret directly into the focused guest input field server-side (pausing .guac recording while typing) without ever exposing plaintext to the caller, LLM context, or audit logs.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "secret_ref"],
                "properties": {
                    "machine": machine_prop(),
                    "secret_ref": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Logical secret reference (e.g. 'pack:<slug>/<key>' or 'runbook:<slug>/<key>')."
                    },
                    "submit_enter": {
                        "type": "boolean",
                        "default": false,
                        "description": "Press Enter after typing the secret (default: false)."
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Type Managed Secret"),
        },
        ToolDefinition {
            name: "guest_recording_start",
            description: "Start a headless .guac console and trajectory recording for a running machine so subsequent agent actions are captured for replay and audit.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Start Headless Recording"),
        },
        ToolDefinition {
            name: "guest_recording_stop",
            description: "Stop an active headless .guac console recording on a machine.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Stop Headless Recording"),
        },
    ]
}
