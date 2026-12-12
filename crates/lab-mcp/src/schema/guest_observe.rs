//! Guest observation, exec, file transfer, UI tree, window focus, condition-wait, and trajectory
//! MCP tool definitions.

use serde_json::json;

use super::{intent_prop, machine_prop, settle_options_schema};
use crate::protocol::{ToolAnnotations, ToolDefinition};

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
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
            annotations: ToolAnnotations::read_only("Wait For Guest Agent"),
        },
        ToolDefinition {
            name: "guest_exec",
            description: "Execute a command inside a running guest via the QEMU guest agent and return exit_code, stdout, stderr, and truncated. Prefer guest_exec over GUI clicks whenever a shell command suffices. Supports explicit shell ('powershell', 'cmd', 'sh', or boolean) and interactive desktop execution (interactive=true).",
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
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Execute Guest Command"),
        },
        ToolDefinition {
            name: "guest_screenshot",
            description: "Capture a live lossless PNG or WebP screenshot of a running guest's display and return it as an MCP image content block paired with authoritative coordinate metadata in structuredContent (width, height, full_width, full_height, logical_width, logical_height, scale_factor, crop_x, crop_y, format). Supports optional cropping (region), full-screen pixel grid overlay (grid=true), and aspect-preserving downscaling (max_long_edge).",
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
                    },
                    "max_long_edge": {
                        "type": "integer",
                        "minimum": 64,
                        "maximum": 8192,
                        "description": "Optional maximum long-edge pixel dimension for aspect-preserving downscaling (e.g. 1280 or 1568)."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["png", "webp"],
                        "default": "png",
                        "description": "Lossless output image encoding format ('png' or 'webp'; default: 'png')."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Capture Guest Screenshot"),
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
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Push File To Guest"),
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
            annotations: ToolAnnotations::read_only("Pull File From Guest"),
        },
        ToolDefinition {
            name: "guest_ui_tree",
            description: "Inspect visible desktop windows and interactive UI elements with epoch-scoped ref_id handles (e.g. 'e1') and exact framebuffer bounding boxes/centers ready for guest_mouse or guest_act. Defaults to compact YAML text output for token efficiency alongside typed structuredContent (epoch, windows, elements, truncated). Requires an unlocked desktop (call guest_unlock first).",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "format": {
                        "type": "string",
                        "enum": ["yaml", "json"],
                        "default": "yaml",
                        "description": "Text representation format ('yaml' for compact token-efficient tree, or 'json'; default: 'yaml')."
                    },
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
            annotations: ToolAnnotations::read_only("Inspect Guest UI Tree"),
        },
        ToolDefinition {
            name: "guest_focus_window",
            description: "Focus and raise a matching desktop window inside a running guest by title substring and/or owning process name.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "title": {
                        "type": "string",
                        "description": "Case-insensitive window title substring to match."
                    },
                    "process_name": {
                        "type": "string",
                        "description": "Case-insensitive owning process name filter."
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Focus Guest Window"),
        },
        ToolDefinition {
            name: "guest_wait_for",
            description: "Wait until a visual, UI accessibility, window, TCP port, or guest process condition becomes true without tight LLM polling loops. Returns matched, elapsed_ms, detail, and optional settle report in structuredContent.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "condition"],
                "properties": {
                    "machine": machine_prop(),
                    "condition": {
                        "type": "object",
                        "required": ["kind"],
                        "description": "Condition to await, tagged by 'kind'.",
                        "oneOf": [
                            {
                                "type": "object",
                                "required": ["kind"],
                                "properties": {
                                    "kind": { "const": "screen_change" },
                                    "threshold": { "type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Minimum changed-pixel fraction (0.0..=1.0)." }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["kind"],
                                "properties": {
                                    "kind": { "const": "screen_settle" },
                                    "settle": settle_options_schema()
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["kind"],
                                "properties": {
                                    "kind": { "const": "ui_element" },
                                    "name": { "type": "string", "description": "Accessible label substring to match." },
                                    "control_type": { "type": "string", "description": "Control role/type (e.g. 'Button', 'Edit')." },
                                    "window": { "type": "string", "description": "Optional window title substring filter." }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["kind", "title"],
                                "properties": {
                                    "kind": { "const": "window" },
                                    "title": { "type": "string", "description": "Case-insensitive top-level window title substring." }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["kind", "port"],
                                "properties": {
                                    "kind": { "const": "port" },
                                    "port": { "type": "integer", "minimum": 1, "maximum": 65535, "description": "TCP port number inside the guest." },
                                    "host": { "type": "string", "description": "Optional bind host inside guest (default 127.0.0.1)." }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["kind", "name"],
                                "properties": {
                                    "kind": { "const": "process" },
                                    "name": { "type": "string", "description": "Process name substring to match inside the guest." }
                                },
                                "additionalProperties": false
                            }
                        ]
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 300_000,
                        "default": 15_000,
                        "description": "Maximum wait duration in milliseconds (default: 15000)."
                    },
                    "poll_ms": {
                        "type": "integer",
                        "minimum": 25,
                        "maximum": 10_000,
                        "default": 250,
                        "description": "Polling cadence in milliseconds (default: 250)."
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Wait For Guest Condition"),
        },
        ToolDefinition {
            name: "get_trajectory",
            description: "Retrieve secret-redacted, intent-annotated JSONL trajectory events synchronized with a machine's active session or a specific console recording UUID. Provide exactly one of 'machine' or 'recording_id'.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "machine": machine_prop(),
                    "recording_id": {
                        "type": "string",
                        "description": "Console recording UUID (see list_recordings). Mutually exclusive with machine."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Optional maximum number of most-recent trajectory events to return."
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::read_only("Get Trajectory Events"),
        },
    ]
}
