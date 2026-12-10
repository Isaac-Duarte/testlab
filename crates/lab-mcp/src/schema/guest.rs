//! Guest inspection, interaction, and assertion MCP tool definitions.

use serde_json::json;

use super::machine_prop;
use crate::protocol::ToolDefinition;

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
