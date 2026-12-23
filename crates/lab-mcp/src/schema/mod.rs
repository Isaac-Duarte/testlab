//! Tool catalog, JSON Schema definitions, profile filtering, and scope mapping exposed by MCP (`tools/list`).

mod defs;

use lab_core::{McpProfile, TokenScope};
use serde_json::{Map, Value, json};

use crate::profiles::tool_in_profile;
use crate::protocol::{ToolAnnotations, ToolDefinition};

pub(super) fn tool(
    name: &'static str,
    description: &'static str,
    annotations: ToolAnnotations,
    input_schema: Value,
) -> ToolDefinition {
    ToolDefinition {
        name,
        description,
        input_schema,
        annotations,
    }
}

pub(super) fn obj(req: &[&str], props: &[(&str, Value)]) -> Value {
    let mut prop_map = Map::with_capacity(props.len());
    for (k, v) in props {
        prop_map.insert((*k).to_owned(), v.clone());
    }
    let mut map = Map::new();
    map.insert("type".into(), json!("object"));
    if !req.is_empty() {
        map.insert("required".into(), json!(req));
    }
    map.insert("properties".into(), Value::Object(prop_map));
    map.insert("additionalProperties".into(), json!(false));
    Value::Object(map)
}

pub(super) fn empty_object() -> Value {
    obj(&[], &[])
}

pub(super) fn machine_only() -> Value {
    obj(&["machine"], &[("machine", machine_prop())])
}

pub(super) fn machine_job(default_timeout: u64) -> Value {
    obj(
        &["machine"],
        &[
            ("machine", machine_prop()),
            ("wait", wait_prop()),
            ("timeout_secs", timeout_prop(default_timeout)),
        ],
    )
}

pub(super) fn str_p(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}

pub(super) fn str_def(default: &str, desc: &str) -> Value {
    json!({ "type": "string", "default": default, "description": desc })
}

pub(super) fn str_len(min: Option<u64>, max: Option<u64>, desc: &str) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("string"));
    if let Some(v) = min {
        m.insert("minLength".into(), json!(v));
    }
    if let Some(v) = max {
        m.insert("maxLength".into(), json!(v));
    }
    m.insert("description".into(), json!(desc));
    Value::Object(m)
}

pub(super) fn bool_p(desc: &str) -> Value {
    json!({ "type": "boolean", "description": desc })
}

pub(super) fn bool_def(default: bool, desc: &str) -> Value {
    json!({ "type": "boolean", "default": default, "description": desc })
}

pub(super) fn int_p(min: Option<i64>, max: Option<i64>, desc: &str) -> Value {
    int_opt(min, max, None, desc)
}

pub(super) fn int_def(min: Option<i64>, max: Option<i64>, default: i64, desc: &str) -> Value {
    int_opt(min, max, Some(default), desc)
}

fn int_opt(min: Option<i64>, max: Option<i64>, default: Option<i64>, desc: &str) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("integer"));
    if let Some(v) = min {
        m.insert("minimum".into(), json!(v));
    }
    if let Some(v) = max {
        m.insert("maximum".into(), json!(v));
    }
    if let Some(v) = default {
        m.insert("default".into(), json!(v));
    }
    m.insert("description".into(), json!(desc));
    Value::Object(m)
}

pub(super) fn num_p(min: Option<f64>, max: Option<f64>, desc: &str) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("number"));
    if let Some(v) = min {
        m.insert("minimum".into(), json!(v));
    }
    if let Some(v) = max {
        m.insert("maximum".into(), json!(v));
    }
    m.insert("description".into(), json!(desc));
    Value::Object(m)
}

pub(super) fn enum_p(vals: &[&str], desc: &str) -> Value {
    json!({ "type": "string", "enum": vals, "description": desc })
}

pub(super) fn enum_def(vals: &[&str], default: &str, desc: &str) -> Value {
    json!({ "type": "string", "enum": vals, "default": default, "description": desc })
}

pub(super) fn str_arr(desc: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": desc })
}

pub(super) fn str_arr_def(desc: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "default": [], "description": desc })
}

pub(super) fn obj_p(desc: &str) -> Value {
    json!({ "type": "object", "description": desc })
}

pub(super) fn machine_prop() -> Value {
    str_p("Machine name, UUID, or unique UUID prefix.")
}

pub(super) fn pack_prop() -> Value {
    str_p("Software pack slug, name, or UUID.")
}

pub(super) fn intent_prop() -> Value {
    str_len(
        None,
        Some(500),
        "Optional short narrative explaining why this step is being taken (recorded in trajectory logs; never include secrets).",
    )
}

pub(super) fn settle_options_schema() -> Value {
    let mut s = obj(
        &[],
        &[
            (
                "grace_ms",
                int_def(
                    Some(0),
                    Some(10_000),
                    100,
                    "Initial delay before first framebuffer diff poll (ms).",
                ),
            ),
            (
                "poll_ms",
                int_def(
                    Some(25),
                    Some(5_000),
                    75,
                    "Interval between consecutive framebuffer polls (ms).",
                ),
            ),
            (
                "stable_ms",
                int_def(
                    Some(50),
                    Some(15_000),
                    300,
                    "Consecutive quiet duration required to declare settled (ms).",
                ),
            ),
            (
                "timeout_ms",
                int_def(
                    Some(100),
                    Some(60_000),
                    3_000,
                    "Maximum total settle wait cap (ms).",
                ),
            ),
            (
                "threshold",
                json!({ "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.002, "description": "Changed-pixel fraction below which consecutive frames count as stable." }),
            ),
        ],
    );
    if let Some(map) = s.as_object_mut() {
        map.insert(
            "description".into(),
            json!("Optional worker-side visual-settle gating parameters."),
        );
    }
    s
}

pub(super) fn wait_prop() -> Value {
    bool_def(
        true,
        "Wait for the background job to finish before returning (default: true).",
    )
}

pub(super) fn timeout_prop(default_secs: u64) -> Value {
    int_def(
        Some(1),
        Some(3600),
        default_secs as i64,
        &format!("Maximum seconds to wait when wait=true (default: {default_secs}, max: 3600)."),
    )
}

/// Required [`TokenScope`] for a given MCP tool name, or `None` if unknown.
pub fn required_scope(tool_name: &str) -> Option<TokenScope> {
    match tool_name {
        "host_capacity"
        | "list_nodes"
        | "get_node_metrics"
        | "list_catalog"
        | "list_images"
        | "list_packs"
        | "list_pack_profiles"
        | "list_runbooks"
        | "list_machines"
        | "get_machine"
        | "get_machine_metrics"
        | "list_recordings"
        | "get_job"
        | "get_job_logs"
        | "wait_for_job"
        | "list_snapshots"
        | "get_network_options"
        | "get_thermal_presets"
        | "get_thermal_sensors"
        | "get_battery_presets"
        | "get_battery"
        | "list_wifi_adapters"
        | "get_wifi"
        | "guest_wait"
        | "get_trajectory" => Some(TokenScope::Read),
        "create_machine"
        | "create_machines"
        | "start_machine"
        | "stop_machine"
        | "hibernate_machine"
        | "restart_machine"
        | "resize_machine"
        | "clone_machine"
        | "move_machine"
        | "attach_media"
        | "eject_media"
        | "delete_machine"
        | "set_expiry"
        | "keep_running"
        | "rename_machine"
        | "cancel_job"
        | "create_snapshot"
        | "revert_snapshot"
        | "delete_snapshot"
        | "make_base_image"
        | "delete_image"
        | "set_network_condition"
        | "set_thermal_sensors"
        | "update_thermal_sensor"
        | "set_battery"
        | "update_battery"
        | "attach_wifi"
        | "detach_wifi" => Some(TokenScope::Vm),
        "install_pack" | "uninstall_pack" | "check_pack_health" | "collect_pack_logs"
        | "run_pack_action" | "run_runbook" => Some(TokenScope::Packs),
        "guest_exec"
        | "guest_screenshot"
        | "guest_push_file"
        | "guest_pull_file"
        | "guest_unlock"
        | "guest_send_keys"
        | "guest_mouse"
        | "guest_release_inputs"
        | "guest_ui_tree"
        | "guest_focus_window"
        | "guest_act"
        | "guest_wait_for"
        | "guest_clipboard"
        | "guest_request_human"
        | "guest_check_human"
        | "guest_type_secret"
        | "guest_recording_start"
        | "guest_recording_stop" => Some(TokenScope::Guest),
        _ => None,
    }
}

/// Returns `true` for tools that can block for tens of seconds or minutes (jobs, guest exec,
/// screenshots, visual settle macros, or condition waits) and therefore benefit from SSE
/// keep-alive streaming over Cloudflare Tunnel.
pub fn is_long_running_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "wait_for_job"
            | "create_machine"
            | "create_machines"
            | "start_machine"
            | "stop_machine"
            | "hibernate_machine"
            | "restart_machine"
            | "resize_machine"
            | "clone_machine"
            | "move_machine"
            | "attach_media"
            | "delete_machine"
            | "create_snapshot"
            | "revert_snapshot"
            | "delete_snapshot"
            | "make_base_image"
            | "install_pack"
            | "uninstall_pack"
            | "check_pack_health"
            | "collect_pack_logs"
            | "run_pack_action"
            | "run_runbook"
            | "guest_exec"
            | "guest_screenshot"
            | "guest_push_file"
            | "guest_pull_file"
            | "guest_unlock"
            | "guest_wait"
            | "guest_ui_tree"
            | "guest_act"
            | "guest_wait_for"
    )
}

/// Return tools filtered by `allowed_scopes` under [`McpProfile::Full`].
pub fn tool_definitions_for(allowed_scopes: Option<&[TokenScope]>) -> Vec<ToolDefinition> {
    tool_definitions_for_profile(allowed_scopes, McpProfile::Full)
}

/// Return tools filtered by both `profile` and `allowed_scopes`.
pub fn tool_definitions_for_profile(
    allowed_scopes: Option<&[TokenScope]>,
    profile: McpProfile,
) -> Vec<ToolDefinition> {
    tool_definitions()
        .into_iter()
        .filter(|t| tool_in_profile(profile, t.name))
        .filter(|t| {
            let Some(allowed) = allowed_scopes else {
                return true;
            };
            required_scope(t.name).is_some_and(|scope| allowed.contains(&scope))
        })
        .collect()
}

/// Return every tool advertised by the Testlab MCP server under [`McpProfile::Full`].
pub fn tool_definitions() -> Vec<ToolDefinition> {
    defs::all()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::profiles::{CUA_PROFILE_TOOLS, INFRA_PROFILE_TOOLS};

    #[test]
    fn every_defined_tool_has_scope_unique_name_and_truthful_annotations() {
        let defs = tool_definitions();
        assert_eq!(defs.len(), 77);

        let mut seen = HashSet::new();
        for d in &defs {
            assert!(seen.insert(d.name), "duplicate tool name '{}'", d.name);
            assert!(
                required_scope(d.name).is_some(),
                "tool '{}' is missing a TokenScope mapping",
                d.name
            );
            assert!(
                d.annotations.title.is_some_and(|t| !t.is_empty()),
                "tool '{}' missing title",
                d.name
            );
            assert!(d.annotations.read_only_hint.is_some(), "{}", d.name);
            assert!(d.annotations.destructive_hint.is_some(), "{}", d.name);
            assert!(d.annotations.idempotent_hint.is_some(), "{}", d.name);
            assert!(d.annotations.open_world_hint.is_some(), "{}", d.name);
            assert_eq!(d.input_schema["type"], "object", "{}", d.name);
            let props = d.input_schema["properties"].as_object().unwrap();
            if let Some(req) = d.input_schema.get("required").and_then(Value::as_array) {
                for field in req {
                    let key = field.as_str().unwrap();
                    assert!(
                        props.contains_key(key),
                        "tool '{}' requires undeclared property '{key}'",
                        d.name
                    );
                }
            }
        }

        let destructive: HashSet<&str> = defs
            .iter()
            .filter(|d| d.annotations.destructive_hint == Some(true))
            .map(|d| d.name)
            .collect();
        assert_eq!(
            destructive,
            HashSet::from([
                "delete_machine",
                "delete_image",
                "revert_snapshot",
                "delete_snapshot",
                "uninstall_pack",
            ])
        );

        for name in [
            "guest_mouse",
            "guest_send_keys",
            "guest_ui_tree",
            "guest_act",
            "create_snapshot",
            "guest_type_secret",
            "guest_request_human",
        ] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            assert_eq!(def.annotations.destructive_hint, Some(false), "{name}");
        }

        let read_only = tool_definitions_for(Some(&[TokenScope::Read]));
        assert_eq!(read_only.len(), 25);
        assert!(
            read_only
                .iter()
                .all(|t| required_scope(t.name) == Some(TokenScope::Read))
        );

        for name in [
            "check_pack_health",
            "collect_pack_logs",
            "guest_clipboard",
            "guest_recording_start",
        ] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            assert_eq!(def.annotations.read_only_hint, Some(false), "{name}");
            assert_eq!(def.annotations.idempotent_hint, Some(false), "{name}");
        }

        for name in ["list_packs", "list_runbooks"] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            let os_enum = def.input_schema["properties"]["os"]["enum"]
                .as_array()
                .unwrap();
            assert_eq!(
                os_enum,
                &[json!("windows"), json!("linux"), json!("mac_os")]
            );
            for v in os_enum {
                assert!(serde_json::from_value::<lab_core::OsFamily>(v.clone()).is_ok());
            }
        }

        for name in ["create_machine", "create_machines"] {
            let def = defs.iter().find(|d| d.name == name).unwrap();
            let nc_obj = &def.input_schema["properties"]["network_condition"]["oneOf"][1];
            assert_eq!(nc_obj["additionalProperties"], false, "{name}");
            let shaping = &nc_obj["properties"]["shaping"];
            assert_eq!(shaping["required"], json!(["delay_ms"]), "{name}");
            assert_eq!(shaping["additionalProperties"], false, "{name}");
        }

        let hitl_def = defs
            .iter()
            .find(|d| d.name == "guest_request_human")
            .unwrap();
        assert!(hitl_def.description.contains("'id'"));
    }

    #[test]
    fn mcp_profiles_filter_cleanly_and_reference_valid_tools() {
        let full = tool_definitions_for_profile(None, McpProfile::Full);
        let cua = tool_definitions_for_profile(None, McpProfile::Cua);
        let infra = tool_definitions_for_profile(None, McpProfile::Infra);

        let full_names: HashSet<&str> = full.iter().map(|d| d.name).collect();
        for &name in CUA_PROFILE_TOOLS.iter().chain(INFRA_PROFILE_TOOLS.iter()) {
            assert!(full_names.contains(name), "unknown tool '{name}'");
        }

        assert_eq!(full.len(), 77);
        assert_eq!(cua.len(), CUA_PROFILE_TOOLS.len());
        assert!((16..=20).contains(&cua.len()), "cua len = {}", cua.len());
        assert_eq!(infra.len(), INFRA_PROFILE_TOOLS.len());

        for name in [
            "guest_act",
            "guest_screenshot",
            "guest_ui_tree",
            "get_trajectory",
        ] {
            assert!(cua.iter().any(|d| d.name == name));
        }
        for name in ["list_nodes", "install_pack"] {
            assert!(!cua.iter().any(|d| d.name == name));
        }
        for name in [
            "create_machine",
            "move_machine",
            "attach_media",
            "eject_media",
            "list_nodes",
            "get_node_metrics",
            "get_machine_metrics",
            "install_pack",
        ] {
            assert!(infra.iter().any(|d| d.name == name));
        }
        for name in ["guest_mouse", "guest_act"] {
            assert!(!infra.iter().any(|d| d.name == name));
        }

        let cua_read_names: HashSet<&str> =
            tool_definitions_for_profile(Some(&[TokenScope::Read]), McpProfile::Cua)
                .into_iter()
                .map(|d| d.name)
                .collect();
        assert_eq!(
            cua_read_names,
            HashSet::from(["list_machines", "get_machine", "get_trajectory"])
        );
    }

    #[test]
    fn long_running_tools_include_cua_streaming_ops() {
        for name in [
            "guest_screenshot",
            "guest_push_file",
            "guest_pull_file",
            "guest_act",
            "guest_wait_for",
        ] {
            assert!(is_long_running_tool(name), "{name}");
        }
    }
}
