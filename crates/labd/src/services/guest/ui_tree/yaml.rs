//! Compact pruned indented YAML serializer for accessibility-tree snapshots.
//!
//! Produces token-efficient YAML snapshots with monotonic `epoch`, visible `windows`, and
//! hierarchical `elements` carrying `ref_id` (`e1`, `e2`…), role, quoted label, bounding box,
//! and non-default interactive states (`[disabled]`, `[focused]`, `[checked]`, `[selected]`,
//! `[expanded]`, `value="..."`, `id="..."`).

use std::fmt::Write as _;

use lab_core::{UiElement, UiTreeResponse};

/// Maximum characters emitted for any element `value` in YAML output.
const MAX_YAML_VALUE_CHARS: usize = 120;

/// Maximum characters emitted for any element `name` or window `title` in YAML output.
const MAX_YAML_NAME_CHARS: usize = 160;

/// Serialize a [`UiTreeResponse`] into compact indented YAML suitable for LLM context windows.
#[must_use]
pub(crate) fn serialize_ui_tree(resp: &UiTreeResponse) -> String {
    let mut out = String::with_capacity(512);
    let _ = writeln!(out, "epoch: {}", resp.epoch);

    if resp.windows.is_empty() {
        out.push_str("windows: []\n");
    } else {
        out.push_str("windows:\n");
        for w in &resp.windows {
            let _ = write!(
                out,
                "  - title: {}",
                quote_yaml_str(&w.title, MAX_YAML_NAME_CHARS)
            );
            if w.active {
                out.push_str(" [active]");
            }
            let _ = write!(out, " ({},{} {}x{})", w.x, w.y, w.width, w.height);
            if let Some(ref proc_name) = w.process_name
                && !proc_name.trim().is_empty()
            {
                let _ = write!(
                    out,
                    " process={}",
                    quote_yaml_str(proc_name.trim(), MAX_YAML_NAME_CHARS)
                );
            }
            out.push('\n');
        }
    }

    if resp.elements.is_empty() {
        out.push_str("elements: []\n");
    } else {
        out.push_str("elements:\n");
        for el in &resp.elements {
            write_element(&mut out, el, 1);
        }
    }

    if resp.truncated {
        out.push_str("truncated: true\n");
    }

    out
}

fn write_element(out: &mut String, el: &UiElement, indent_level: usize) {
    for _ in 0..indent_level {
        out.push_str("  ");
    }
    out.push_str("- ");
    if let Some(ref rid) = el.ref_id {
        out.push_str(rid);
        out.push(' ');
    }
    let role = normalize_role(&el.control_type);
    out.push_str(&role);
    if !el.name.trim().is_empty() {
        out.push(' ');
        out.push_str(&quote_yaml_str(el.name.trim(), MAX_YAML_NAME_CHARS));
    }
    if let Some(ref val) = el.value
        && !val.is_empty()
    {
        let _ = write!(out, " value={}", quote_yaml_str(val, MAX_YAML_VALUE_CHARS));
    }
    if let Some(ref aid) = el.automation_id
        && !aid.trim().is_empty()
    {
        let _ = write!(
            out,
            " id={}",
            quote_yaml_str(aid.trim(), MAX_YAML_NAME_CHARS)
        );
    }

    let _ = write!(out, " ({},{} {}x{})", el.x, el.y, el.width, el.height);

    // Emit compact state tags only when non-default/informative.
    let mut tags: Vec<&'static str> = Vec::new();
    if !el.enabled {
        tags.push("disabled");
    }
    if el.focused {
        tags.push("focused");
    }
    if let Some(checked) = el.checked {
        tags.push(if checked { "checked" } else { "unchecked" });
    }
    if el.selected == Some(true) {
        tags.push("selected");
    }
    if let Some(expanded) = el.expanded {
        tags.push(if expanded { "expanded" } else { "collapsed" });
    }
    if !tags.is_empty() {
        let _ = write!(out, " [{}]", tags.join(","));
    }

    if el.children.is_empty() {
        out.push('\n');
    } else {
        out.push_str(":\n");
        for child in &el.children {
            write_element(out, child, indent_level + 1);
        }
    }
}

fn normalize_role(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "control".into();
    }
    trimmed
        .strip_prefix("AX")
        .unwrap_or(trimmed)
        .to_ascii_lowercase()
        .replace(' ', "_")
}

fn quote_yaml_str(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars) + 2);
    out.push('"');
    for (count, ch) in raw.chars().enumerate() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use lab_core::UiWindow;

    use super::*;

    #[test]
    fn serialize_ui_tree_renders_pruned_hierarchical_yaml() {
        let resp = UiTreeResponse {
            epoch: 7,
            yaml: None,
            windows: vec![UiWindow {
                title: "Settings".into(),
                class_name: Some("ApplicationFrameWindow".into()),
                process_name: Some("SystemSettings".into()),
                x: 0,
                y: 0,
                width: 1280,
                height: 800,
                center_x: 640,
                center_y: 400,
                active: true,
            }],
            elements: vec![
                UiElement {
                    ref_id: Some("e1".into()),
                    name: "Network".into(),
                    control_type: "TreeItem".into(),
                    automation_id: Some("nav_net".into()),
                    value: None,
                    x: 10,
                    y: 40,
                    width: 200,
                    height: 32,
                    center_x: 110,
                    center_y: 56,
                    enabled: true,
                    focused: true,
                    checked: None,
                    selected: Some(true),
                    expanded: Some(true),
                    children: vec![UiElement {
                        ref_id: Some("e2".into()),
                        name: "Proxy".into(),
                        control_type: "CheckBox".into(),
                        automation_id: None,
                        value: None,
                        x: 240,
                        y: 80,
                        width: 120,
                        height: 24,
                        center_x: 300,
                        center_y: 92,
                        enabled: false,
                        focused: false,
                        checked: Some(false),
                        selected: None,
                        expanded: None,
                        children: Vec::new(),
                    }],
                },
                UiElement {
                    ref_id: Some("e3".into()),
                    name: "Search".into(),
                    control_type: "AXTextField".into(),
                    automation_id: None,
                    value: Some("wifi \"5G\"".into()),
                    x: 240,
                    y: 20,
                    width: 300,
                    height: 28,
                    center_x: 390,
                    center_y: 34,
                    enabled: true,
                    focused: false,
                    checked: None,
                    selected: None,
                    expanded: None,
                    children: Vec::new(),
                },
            ],
            truncated: true,
        };

        let yaml = serialize_ui_tree(&resp);
        assert!(yaml.contains("epoch: 7\n"), "{yaml}");
        assert!(
            yaml.contains("title: \"Settings\" [active] (0,0 1280x800) process=\"SystemSettings\""),
            "{yaml}"
        );
        assert!(
            yaml.contains(
                "  - e1 treeitem \"Network\" id=\"nav_net\" (10,40 200x32) [focused,selected,expanded]:\n"
            ),
            "{yaml}"
        );
        assert!(
            yaml.contains("    - e2 checkbox \"Proxy\" (240,80 120x24) [disabled,unchecked]\n"),
            "{yaml}"
        );
        assert!(
            yaml.contains(
                "  - e3 textfield \"Search\" value=\"wifi \\\"5G\\\"\" (240,20 300x28)\n"
            ),
            "{yaml}"
        );
        assert!(yaml.ends_with("truncated: true\n"), "{yaml}");
    }
}
