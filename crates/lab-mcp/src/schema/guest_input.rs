//! Direct guest input (unlock, keyboard, mouse, panic release, clipboard) MCP tool definitions.

use serde_json::json;

use super::{intent_prop, machine_prop};
use crate::protocol::{ToolAnnotations, ToolDefinition};

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "guest_unlock",
            description: "Unlock or sign into a running guest's graphical console desktop server-side (reattaching disconnected Windows sessions or signing in via virtual keyboard without exposing credentials) so guest_screenshot and guest_ui_tree show the desktop.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Unlock Guest Desktop"),
        },
        ToolDefinition {
            name: "guest_send_keys",
            description: "Send named keyboard chords (e.g. 'Enter', 'Escape', 'Ctrl+Alt+Delete', 'Win+R', 'Alt+F4') and/or text to a running guest's virtual keyboard. Supports split key actions ('press', 'down', 'up', 'hold' with hold_ms), Unicode typing modes ('ascii', 'clipboard', 'auto'), and release_all to clear stuck keys. Never pass passwords—use guest_type_secret instead.",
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
                        "description": "Named keys or '+'-joined chords to send in order (e.g. ['Win+R'], ['Ctrl+Alt+Delete'], ['Enter'])."
                    },
                    "text": {
                        "type": "string",
                        "maxLength": 2048,
                        "description": "Text to type after keys (US-ASCII evdev by default; set unicode_mode='auto' or 'clipboard' for Unicode or longer text)."
                    },
                    "delay_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 500,
                        "default": 40,
                        "description": "Milliseconds between keyboard events (0-500, default: 40)."
                    },
                    "action": {
                        "type": "string",
                        "enum": ["press", "down", "up", "hold"],
                        "default": "press",
                        "description": "Key action mode: 'press' (default atomic press+release), 'down', 'up', or 'hold' (requires hold_ms)."
                    },
                    "hold_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10_000,
                        "description": "Duration in milliseconds to hold key(s) when action='hold'."
                    },
                    "unicode_mode": {
                        "type": "string",
                        "enum": ["ascii", "clipboard", "auto"],
                        "default": "ascii",
                        "description": "Strategy for typing text: 'ascii' (direct evdev keycodes), 'clipboard' (save/paste/restore clipboard), or 'auto'."
                    },
                    "release_all": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, release all currently held keys, modifiers, and mouse buttons before (or instead of) sending keys."
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Send Guest Keys"),
        },
        ToolDefinition {
            name: "guest_mouse",
            description: "Send pointer actions (click, double_click, triple_click, right_click, middle_click, move, mouse_down, mouse_up, drag, scroll) to a running guest's virtual USB tablet. Target either an epoch-scoped target_ref (+ epoch) from guest_ui_tree or native framebuffer pixel coordinates (x, y) from guest_screenshot.",
            input_schema: json!({
                "type": "object",
                "required": ["machine", "action"],
                "properties": {
                    "machine": machine_prop(),
                    "action": {
                        "type": "string",
                        "enum": [
                            "click",
                            "double_click",
                            "triple_click",
                            "right_click",
                            "middle_click",
                            "move",
                            "mouse_down",
                            "mouse_up",
                            "drag",
                            "scroll"
                        ],
                        "description": "Pointer action to perform at (x, y) or target_ref."
                    },
                    "x": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target X coordinate in framebuffer pixels (0..screen_width). Required unless target_ref is provided."
                    },
                    "y": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Target Y coordinate in framebuffer pixels (0..screen_height). Required unless target_ref is provided."
                    },
                    "target_ref": {
                        "type": "string",
                        "description": "Epoch-scoped UI element reference from guest_ui_tree (e.g. 'e5') resolved server-side to its click center."
                    },
                    "epoch": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "UI tree snapshot epoch paired with target_ref for staleness detection."
                    },
                    "modifiers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "default": [],
                        "description": "Optional modifier keys held during the pointer action (e.g. ['Ctrl'], ['Shift'])."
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
                        "description": "Vertical scroll wheel ticks (positive = up, negative = down; in -20..=20)."
                    },
                    "scroll_dx": {
                        "type": "integer",
                        "minimum": -20,
                        "maximum": 20,
                        "description": "Horizontal scroll wheel ticks (positive = right, negative = left; in -20..=20)."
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
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::write("Send Guest Mouse Input"),
        },
        ToolDefinition {
            name: "guest_release_inputs",
            description: "Panic-release every held keyboard key, modifier (Ctrl/Alt/Shift/Meta), and mouse button on a running guest to recover from stuck input state.",
            input_schema: json!({
                "type": "object",
                "required": ["machine"],
                "properties": {
                    "machine": machine_prop(),
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Release All Guest Inputs"),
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
                    },
                    "intent": intent_prop()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations::idempotent_write("Access Guest Clipboard"),
        },
    ]
}
