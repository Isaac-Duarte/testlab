//! Desktop accessibility tree (`guest_ui_tree`) and window focus contracts.

api_type! {
    /// Serialization format returned by `POST /api/machines/{id}/ui-tree`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum UiTreeFormat {
        /// Structured JSON arrays (`windows` + `elements`, default for HTTP API compatibility).
        #[default]
        Json,
        /// Compact indented YAML accessibility snapshot in [`UiTreeResponse::yaml`].
        Yaml,
    }

    /// `POST /api/machines/{id}/ui-tree`: inspect visible desktop windows and interactive UI elements.
    #[derive(Default)]
    pub struct UiTreeRequest {
        /// Desired output format (`json` or `yaml`; defaults to `json`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub format: Option<UiTreeFormat>,
        /// Optional case-insensitive window title substring filter.
        #[serde(default)]
        #[ts(optional)]
        pub window: Option<String>,
        /// Maximum UI tree traversal depth (default 3, clamped to 1..=6).
        #[serde(default)]
        #[ts(optional)]
        pub max_depth: Option<u32>,
        /// Maximum interactive UI elements to return (default 150, clamped to 1..=500).
        #[serde(default)]
        #[ts(optional)]
        pub max_elements: Option<u32>,
    }

    /// Visible top-level desktop window reported by `POST /api/machines/{id}/ui-tree`.
    pub struct UiWindow {
        /// Window title text.
        pub title: String,
        /// Platform window class name when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub class_name: Option<String>,
        /// Owning process name when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub process_name: Option<String>,
        /// Left edge in framebuffer pixels.
        pub x: i32,
        /// Top edge in framebuffer pixels.
        pub y: i32,
        /// Window width in pixels.
        pub width: i32,
        /// Window height in pixels.
        pub height: i32,
        /// Horizontal center coordinate in framebuffer pixels (ready for `guest_mouse`).
        pub center_x: i32,
        /// Vertical center coordinate in framebuffer pixels (ready for `guest_mouse`).
        pub center_y: i32,
        /// `true` if this window currently holds desktop focus.
        pub active: bool,
    }

    /// Interactive UI element reported by `POST /api/machines/{id}/ui-tree`.
    pub struct UiElement {
        /// Ephemeral epoch-scoped element reference (e.g. `"e1"`, `"e2"`) for `target_ref` clicks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub ref_id: Option<String>,
        /// Accessible label or display text.
        pub name: String,
        /// Control role/type (e.g. `"Button"`, `"Edit"`, `"MenuItem"`, `"CheckBox"`).
        pub control_type: String,
        /// Platform automation identifier when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub automation_id: Option<String>,
        /// Current control value (e.g. text-input content or slider value) when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub value: Option<String>,
        /// Left edge in framebuffer pixels.
        pub x: i32,
        /// Top edge in framebuffer pixels.
        pub y: i32,
        /// Element width in pixels.
        pub width: i32,
        /// Element height in pixels.
        pub height: i32,
        /// Horizontal center coordinate in framebuffer pixels (ready for `guest_mouse`).
        pub center_x: i32,
        /// Vertical center coordinate in framebuffer pixels (ready for `guest_mouse`).
        pub center_y: i32,
        /// `true` if the control is currently enabled for user input.
        pub enabled: bool,
        /// `true` if the control currently holds keyboard focus.
        #[serde(default)]
        pub focused: bool,
        /// Tri-state checked flag for checkboxes/radio controls (`None` when not applicable).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub checked: Option<bool>,
        /// Selection state for list/tab/option items (`None` when not applicable).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub selected: Option<bool>,
        /// Expansion state for tree nodes/menus/accordions (`None` when not applicable).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub expanded: Option<bool>,
        /// Pruned interactive descendant elements when hierarchical mode is populated.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schema(no_recursion)]
        #[ts(as = "Option<Vec<UiElement>>", optional)]
        pub children: Vec<Self>,
    }

    /// Response of `POST /api/machines/{id}/ui-tree`.
    pub struct UiTreeResponse {
        /// Monotonic per-machine snapshot epoch invalidated on stop, revert, reboot, or HITL resume.
        #[serde(default)]
        pub epoch: u64,
        /// Compact indented YAML representation when `format: "yaml"` was requested.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub yaml: Option<String>,
        /// Visible top-level desktop windows.
        pub windows: Vec<UiWindow>,
        /// Interactive descendant UI elements (up to `max_elements`).
        pub elements: Vec<UiElement>,
        /// `true` if elements were capped at `max_elements`.
        pub truncated: bool,
    }

    /// `POST /api/machines/{id}/focus-window`: focus and raise a matching desktop window.
    #[derive(Default)]
    pub struct FocusWindowRequest {
        /// Optional case-insensitive window title substring to match.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub title: Option<String>,
        /// Optional case-insensitive owning process name filter.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub process_name: Option<String>,
        /// Optional intent narrative recorded in trajectory logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
    }
}

#[cfg(test)]
mod tests {
    use utoipa::PartialSchema as _;

    use super::*;

    #[test]
    fn ui_element_backward_compat_deserialization_and_schema_terminates() {
        // Legacy probe JSON without new optional fields still deserializes cleanly.
        let legacy = r#"{
            "windows": [],
            "elements": [{
                "name": "OK",
                "control_type": "Button",
                "x": 10, "y": 20, "width": 80, "height": 30,
                "center_x": 50, "center_y": 35,
                "enabled": true
            }],
            "truncated": false
        }"#;
        let resp: UiTreeResponse = serde_json::from_str(legacy).unwrap();
        assert_eq!(resp.epoch, 0);
        assert!(resp.yaml.is_none());
        assert_eq!(resp.elements.len(), 1);
        assert!(!resp.elements[0].focused);
        assert!(resp.elements[0].children.is_empty());

        // Ensure recursive `UiElement::schema()` terminates cleanly with `no_recursion`.
        let _schema = UiElement::schema();
        let _resp_schema = UiTreeResponse::schema();
    }
}
