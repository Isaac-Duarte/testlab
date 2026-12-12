//! Batched sequential macro (`guest_act`) MCP tool definition.

use serde_json::json;

use super::{intent_prop, machine_prop, settle_options_schema};
use crate::protocol::{ToolAnnotations, ToolDefinition};

fn pointer_step_schema(action: &str, with_modifiers: bool, with_button: bool) -> serde_json::Value {
    let mut props = serde_json::Map::new();
    props.insert("action".into(), json!({ "const": action }));
    props.insert("x".into(), json!({ "type": "integer", "minimum": 0 }));
    props.insert("y".into(), json!({ "type": "integer", "minimum": 0 }));
    props.insert("target_ref".into(), json!({ "type": "string" }));
    props.insert("epoch".into(), json!({ "type": "integer", "minimum": 0 }));
    if with_button {
        props.insert(
            "button".into(),
            json!({ "type": "string", "enum": ["left", "middle", "right"] }),
        );
    }
    if with_modifiers {
        props.insert(
            "modifiers".into(),
            json!({ "type": "array", "items": { "type": "string" } }),
        );
    }
    json!({
        "type": "object",
        "required": ["action"],
        "properties": props,
        "additionalProperties": false
    })
}

pub(super) fn defs() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "guest_act",
        description: "Execute a predictable sequence of mouse, keyboard, and sleep steps in one worker-side macro call, optionally gated by visual settle and returning a single post-action (or fail-fast) screenshot plus structured execution/settle metadata.",
        input_schema: json!({
            "type": "object",
            "required": ["machine", "steps"],
            "properties": {
                "machine": machine_prop(),
                "steps": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 64,
                    "description": "Ordered actions executed strictly sequentially, failing fast on the first error and releasing held inputs on failure.",
                    "items": {
                        "type": "object",
                        "required": ["action"],
                        "oneOf": [
                            pointer_step_schema("click", true, false),
                            pointer_step_schema("double_click", true, false),
                            pointer_step_schema("triple_click", true, false),
                            pointer_step_schema("right_click", true, false),
                            pointer_step_schema("middle_click", true, false),
                            pointer_step_schema("move", false, false),
                            pointer_step_schema("mouse_down", true, true),
                            pointer_step_schema("mouse_up", true, true),
                            {
                                "type": "object",
                                "required": ["action", "x", "y", "to_x", "to_y"],
                                "properties": {
                                    "action": { "const": "drag" },
                                    "x": { "type": "integer", "minimum": 0 },
                                    "y": { "type": "integer", "minimum": 0 },
                                    "to_x": { "type": "integer", "minimum": 0 },
                                    "to_y": { "type": "integer", "minimum": 0 },
                                    "modifiers": { "type": "array", "items": { "type": "string" } }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["action"],
                                "properties": {
                                    "action": { "const": "scroll" },
                                    "x": { "type": "integer", "minimum": 0 },
                                    "y": { "type": "integer", "minimum": 0 },
                                    "target_ref": { "type": "string" },
                                    "epoch": { "type": "integer", "minimum": 0 },
                                    "delta_y": { "type": "integer", "minimum": -20, "maximum": 20 },
                                    "delta_x": { "type": "integer", "minimum": -20, "maximum": 20 },
                                    "modifiers": { "type": "array", "items": { "type": "string" } }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["action", "text"],
                                "properties": {
                                    "action": { "const": "type" },
                                    "text": { "type": "string", "maxLength": 2048 },
                                    "delay_ms": { "type": "integer", "minimum": 0, "maximum": 500 },
                                    "unicode_mode": { "type": "string", "enum": ["ascii", "clipboard", "auto"] }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["action", "keys"],
                                "properties": {
                                    "action": { "const": "key" },
                                    "keys": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64 },
                                    "delay_ms": { "type": "integer", "minimum": 0, "maximum": 500 }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["action", "keys", "hold_ms"],
                                "properties": {
                                    "action": { "const": "hold_key" },
                                    "keys": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 16 },
                                    "hold_ms": { "type": "integer", "minimum": 1, "maximum": 10_000 }
                                },
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "required": ["action", "ms"],
                                "properties": {
                                    "action": { "const": "sleep" },
                                    "ms": { "type": "integer", "minimum": 1, "maximum": 30_000 }
                                },
                                "additionalProperties": false
                            }
                        ]
                    }
                },
                "settle": settle_options_schema(),
                "include_screenshot": {
                    "type": "boolean",
                    "default": false,
                    "description": "When true, return a post-action (or fail-fast) screenshot image block alongside structuredContent."
                },
                "max_long_edge": {
                    "type": "integer",
                    "minimum": 64,
                    "maximum": 8192,
                    "description": "Optional maximum long-edge pixel dimension for the returned screenshot."
                },
                "format": {
                    "type": "string",
                    "enum": ["png", "webp"],
                    "description": "Optional lossless encoding format ('png' or 'webp') for the returned screenshot."
                },
                "screen_width": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional framebuffer width hint paired with screen_height."
                },
                "screen_height": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional framebuffer height hint paired with screen_width."
                },
                "intent": intent_prop()
            },
            "additionalProperties": false
        }),
        annotations: ToolAnnotations::write("Execute Guest Action Macro"),
    }]
}
