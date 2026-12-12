//! Structural, semantic, parameter-binding, and install-option validation for packs and
//! runbooks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use regex::RegexBuilder;

use crate::{LabError, LabResult, OsFamily};

use super::{
    ArtifactSource, GuidedSpec, InstallOptionDef, LogCollectorSpec, MANIFEST_SCHEMA_VERSION,
    MAX_GUIDED_STEP_CHARS, MAX_GUIDED_STEPS, MAX_PACK_ARTIFACT_BYTES, MAX_PARAM_KEY_LEN,
    MAX_REGEX_PATTERN_LEN, MAX_SLUG_LEN, OsPackSpec, PackArtifactSpec, PackHookSpec, PackManifest,
    PackMode, PackOsOverrides, PackShell, ParamDef, ParamKind, RunbookManifest,
};

/// Compiled DFA/NFA size limit applied when validating manifest regexes (256 KiB).
const MAX_REGEX_COMPILED_SIZE: usize = 256 * 1024;

/// Maximum hook timeout in seconds (2 hours).
const MAX_HOOK_TIMEOUT_SECS: u32 = 7_200;

/// Maximum post-install health settling window in seconds (30 minutes).
const MAX_POST_CHECK_WAIT_SECS: u32 = 1_800;

/// Validate a pack, action, or runbook slug (`^[a-z0-9][a-z0-9-]{0,47}$`).
pub fn validate_slug(slug: &str) -> LabResult<()> {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SLUG_LEN {
        return Err(LabError::invalid(
            format!("slug must be 1 to {MAX_SLUG_LEN} characters"),
            Some(
                "Use lowercase ASCII letters, digits, and hyphens starting with a letter or digit.",
            ),
        )
        .on_field("slug"));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(LabError::invalid(
            format!("slug '{slug}' must start with a lowercase letter or digit"),
            Some("Use lowercase ASCII letters, digits, and hyphens (e.g. 'my-pack')."),
        )
        .on_field("slug"));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(LabError::invalid(
            format!("slug '{slug}' contains invalid characters"),
            Some("Only lowercase ASCII letters, digits, and '-' are allowed."),
        )
        .on_field("slug"));
    }
    Ok(())
}

/// Validate a parameter or install-option key (`^[a-z][a-z0-9_]{0,47}$`).
pub fn validate_param_key(key: &str) -> LabResult<()> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PARAM_KEY_LEN {
        return Err(LabError::invalid(
            format!("parameter key must be 1 to {MAX_PARAM_KEY_LEN} characters"),
            Some("Use lowercase ASCII letters, digits, and underscores starting with a letter."),
        )
        .on_field("key"));
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err(LabError::invalid(
            format!("parameter key '{key}' must start with a lowercase letter"),
            Some("Use snake_case ASCII identifiers (e.g. 'api_endpoint')."),
        )
        .on_field("key"));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return Err(LabError::invalid(
            format!("parameter key '{key}' contains invalid characters"),
            Some("Only lowercase ASCII letters, digits, and '_' are allowed."),
        )
        .on_field("key"));
    }
    Ok(())
}

fn validate_regex(pattern: &str, field: &str) -> LabResult<regex::Regex> {
    if pattern.is_empty() || pattern.len() > MAX_REGEX_PATTERN_LEN {
        return Err(LabError::invalid(
            format!("regex pattern must be 1 to {MAX_REGEX_PATTERN_LEN} bytes"),
            None,
        )
        .on_field(field));
    }
    RegexBuilder::new(pattern)
        .size_limit(MAX_REGEX_COMPILED_SIZE)
        .build()
        .map_err(|e| {
            LabError::invalid(
                format!("invalid regular expression: {e}"),
                Some("Fix the regex syntax or simplify the pattern."),
            )
            .on_field(field)
        })
}

fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f) || s.chars().any(char::is_control)
}

fn validate_relative_zip_path(path: &str, field: &str) -> LabResult<()> {
    if has_control_char(path) {
        return Err(LabError::invalid(
            "output_file must not contain control characters",
            Some("Use a relative path like 'Event Log/events.txt'."),
        )
        .on_field(field));
    }
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(LabError::invalid("output_file cannot be empty", None).on_field(field));
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains(':')
        || trimmed
            .split(['/', '\\'])
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(LabError::invalid(
            format!("output_file '{path}' must be a clean relative path without '..' or ':'"),
            Some("Use a relative path like 'Event Log/events.txt'."),
        )
        .on_field(field));
    }
    Ok(())
}

fn validate_safe_filename(name: &str, field: &str) -> LabResult<()> {
    if name.trim().is_empty()
        || name.trim() != name
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || has_control_char(name)
    {
        return Err(LabError::invalid(
            "fallback_filename must be a plain file name without path separators, drive letters, control characters, or leading/trailing whitespace",
            None,
        )
        .on_field(field));
    }
    Ok(())
}

fn validate_sha256_hex(hex_str: &str, field: &str) -> LabResult<()> {
    if hex_str.len() != 64 || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LabError::invalid(
            "sha256_pin must be exactly 64 hexadecimal characters",
            None,
        )
        .on_field(field));
    }
    Ok(())
}

fn validate_param_list(
    params: &[ParamDef],
    field_prefix: &str,
    allow_secret: bool,
) -> LabResult<()> {
    let mut seen = HashSet::with_capacity(params.len());
    for (idx, param) in params.iter().enumerate() {
        let pf = format!("{field_prefix}[{idx}]");
        validate_param_key(&param.key).map_err(|e| e.on_field(&format!("{pf}.key")))?;
        if !seen.insert(param.key.as_str()) {
            return Err(LabError::invalid(
                format!("duplicate parameter key '{}'", param.key),
                None,
            )
            .on_field(&format!("{pf}.key")));
        }
        if param.label.trim().is_empty() {
            return Err(LabError::invalid("parameter label cannot be empty", None)
                .on_field(&format!("{pf}.label")));
        }
        if !allow_secret && param.kind == ParamKind::Secret {
            return Err(LabError::invalid(
                format!("secret parameter '{}' is not allowed here", param.key),
                Some("Action parameters must be non-secret; store secrets on a PackProfile."),
            )
            .on_field(&format!("{pf}.kind")));
        }
        if param.kind == ParamKind::Secret && param.member_visible {
            return Err(LabError::invalid(
                format!("secret parameter '{}' cannot be member_visible", param.key),
                None,
            )
            .on_field(&format!("{pf}.member_visible")));
        }
        if param.kind == ParamKind::Secret && param.default.is_some() {
            return Err(LabError::invalid(
                format!(
                    "secret parameter '{}' cannot define a default value in a manifest",
                    param.key
                ),
                Some("Bind secret values in a PackProfile or runbook secret store instead."),
            )
            .on_field(&format!("{pf}.default")));
        }
        if param.allow_type_secret && param.kind != ParamKind::Secret {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' only allows 'allow_type_secret' when kind is 'secret'",
                    param.key
                ),
                Some("Set kind = \"secret\" to opt a parameter into keyboard secret injection."),
            )
            .on_field(&format!("{pf}.allow_type_secret")));
        }

        let compiled_pattern = match param.pattern.as_deref() {
            Some(pat) => Some(validate_regex(pat, &format!("{pf}.pattern"))?),
            None => None,
        };

        if param.kind == ParamKind::Enum {
            if param.values.is_empty() {
                return Err(LabError::invalid(
                    format!(
                        "enum parameter '{}' must define at least one value",
                        param.key
                    ),
                    None,
                )
                .on_field(&format!("{pf}.values")));
            }
            let mut seen_vals = HashSet::with_capacity(param.values.len());
            for val in &param.values {
                if val.is_empty() || !seen_vals.insert(val.as_str()) {
                    return Err(LabError::invalid(
                        format!(
                            "enum parameter '{}' has an empty or duplicate value '{val}'",
                            param.key
                        ),
                        None,
                    )
                    .on_field(&format!("{pf}.values")));
                }
            }
        } else if !param.values.is_empty() {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' only allows 'values' when kind is 'enum'",
                    param.key
                ),
                None,
            )
            .on_field(&format!("{pf}.values")));
        }

        if let Some(default_val) = &param.default {
            validate_value_for_kind(
                default_val,
                param.kind,
                &param.values,
                compiled_pattern.as_ref(),
                "default value",
                param.effective_scrub(),
                &format!("{pf}.default"),
            )?;
        }

        if let Some(req) = param.requires_param.as_deref() {
            validate_param_key(req).map_err(|e| e.on_field(&format!("{pf}.requires_param")))?;
            if req == param.key {
                return Err(LabError::invalid(
                    format!("parameter '{}' cannot require itself", param.key),
                    None,
                )
                .on_field(&format!("{pf}.requires_param")));
            }
        }
    }

    // Verify all `requires_param` targets exist and contain no cycles.
    let deps: HashMap<&str, &str> = params
        .iter()
        .filter_map(|p| p.requires_param.as_deref().map(|req| (p.key.as_str(), req)))
        .collect();
    for (idx, param) in params.iter().enumerate() {
        let Some(req) = param.requires_param.as_deref() else {
            continue;
        };
        let field = format!("{field_prefix}[{idx}].requires_param");
        if !seen.contains(req) {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' requires unknown parameter '{req}'",
                    param.key
                ),
                None,
            )
            .on_field(&field));
        }
        let mut cursor = req;
        let mut visited = BTreeSet::new();
        visited.insert(param.key.as_str());
        while let Some(&next) = deps.get(cursor) {
            if !visited.insert(cursor) {
                return Err(LabError::invalid(
                    format!(
                        "parameter '{}' has a cyclic requires_param chain",
                        param.key
                    ),
                    None,
                )
                .on_field(&field));
            }
            cursor = next;
        }
    }

    Ok(())
}

fn validate_value_for_kind(
    value: &serde_json::Value,
    kind: ParamKind,
    enum_values: &[String],
    pattern: Option<&regex::Regex>,
    label: &str,
    scrub: bool,
    field: &str,
) -> LabResult<()> {
    match kind {
        ParamKind::String | ParamKind::Secret => {
            let Some(s) = value.as_str() else {
                return Err(
                    LabError::invalid(format!("{label} must be a string"), None).on_field(field)
                );
            };
            if let Some(re) = pattern
                && !re.is_match(s)
            {
                let msg = if scrub {
                    format!("{label} does not match required pattern")
                } else {
                    format!("{label} '{s}' does not match pattern")
                };
                return Err(LabError::invalid(msg, None).on_field(field));
            }
        }
        ParamKind::Bool => {
            if !value.is_boolean() {
                return Err(
                    LabError::invalid(format!("{label} must be a boolean"), None).on_field(field),
                );
            }
        }
        ParamKind::Int => {
            if !(value.is_i64() || value.is_u64()) {
                return Err(
                    LabError::invalid(format!("{label} must be an integer"), None).on_field(field),
                );
            }
        }
        ParamKind::Enum => {
            let Some(s) = value.as_str() else {
                return Err(
                    LabError::invalid(format!("enum {label} must be a string"), None)
                        .on_field(field),
                );
            };
            if !enum_values.iter().any(|allowed| allowed == s) {
                let msg = if scrub {
                    format!("{label} is not in allowed enum values")
                } else {
                    format!("{label} '{s}' is not in allowed enum values")
                };
                return Err(LabError::invalid(msg, None).on_field(field));
            }
        }
    }
    Ok(())
}

fn validate_install_options(options: &[InstallOptionDef]) -> LabResult<()> {
    let mut seen = HashSet::with_capacity(options.len());
    for (idx, opt) in options.iter().enumerate() {
        let pf = format!("install_options[{idx}]");
        validate_param_key(&opt.key).map_err(|e| e.on_field(&format!("{pf}.key")))?;
        if !seen.insert(opt.key.as_str()) {
            return Err(LabError::invalid(
                format!("duplicate install option key '{}'", opt.key),
                None,
            )
            .on_field(&format!("{pf}.key")));
        }
        if opt.label.trim().is_empty() {
            return Err(
                LabError::invalid("install option label cannot be empty", None)
                    .on_field(&format!("{pf}.label")),
            );
        }
        match opt.kind {
            ParamKind::Bool => {
                if !opt.values.is_empty() {
                    return Err(LabError::invalid(
                        format!(
                            "boolean install option '{}' cannot specify enum values",
                            opt.key
                        ),
                        None,
                    )
                    .on_field(&format!("{pf}.values")));
                }
            }
            ParamKind::Enum => {
                if opt.defer_start {
                    return Err(LabError::invalid(
                        format!(
                            "install option '{}' with defer_start = true must have kind = \"bool\"",
                            opt.key
                        ),
                        None,
                    )
                    .on_field(&format!("{pf}.defer_start")));
                }
                if opt.values.is_empty() {
                    return Err(LabError::invalid(
                        format!("enum install option '{}' must define values", opt.key),
                        None,
                    )
                    .on_field(&format!("{pf}.values")));
                }
                let mut seen_vals = HashSet::with_capacity(opt.values.len());
                for val in &opt.values {
                    if val.is_empty() || !seen_vals.insert(val.as_str()) {
                        return Err(LabError::invalid(
                            format!(
                                "enum install option '{}' has an empty or duplicate value '{val}'",
                                opt.key
                            ),
                            None,
                        )
                        .on_field(&format!("{pf}.values")));
                    }
                }
            }
            ParamKind::String | ParamKind::Secret | ParamKind::Int => {
                return Err(LabError::invalid(
                    format!(
                        "install option '{}' must have kind 'bool' or 'enum'",
                        opt.key
                    ),
                    Some("Use [[params]] for string, int, or secret values."),
                )
                .on_field(&format!("{pf}.kind")));
            }
        }
        if let Some(default_val) = &opt.default {
            validate_value_for_kind(
                default_val,
                opt.kind,
                &opt.values,
                None,
                "default value",
                false,
                &format!("{pf}.default"),
            )?;
        }
    }
    Ok(())
}

fn validate_hook(
    hook: &PackHookSpec,
    os: OsFamily,
    default_shell: Option<PackShell>,
    field_prefix: &str,
) -> LabResult<()> {
    if hook.script.trim().is_empty() {
        return Err(LabError::invalid("hook script cannot be empty", None)
            .on_field(&format!("{field_prefix}.script")));
    }
    let Some(effective_shell) = hook.shell.or(default_shell) else {
        return Err(LabError::invalid(
            "hook requires a shell interpreter (set 'shell' on the hook or parent OS spec)",
            None,
        )
        .on_field(&format!("{field_prefix}.shell")));
    };
    if !effective_shell.is_compatible_with(os) {
        return Err(LabError::invalid(
            format!(
                "shell '{}' is not compatible with target OS '{os:?}'",
                effective_shell.as_str()
            ),
            Some("Use 'powershell'/'pwsh' on Windows and 'sh'/'bash'/'pwsh' on Linux or macOS."),
        )
        .on_field(&format!("{field_prefix}.shell")));
    }
    if let Some(t) = hook.timeout_secs
        && (t == 0 || t > MAX_HOOK_TIMEOUT_SECS)
    {
        return Err(LabError::invalid(
            format!("timeout_secs must be between 1 and {MAX_HOOK_TIMEOUT_SECS}"),
            None,
        )
        .on_field(&format!("{field_prefix}.timeout_secs")));
    }
    if let Some(w) = hook.post_check_wait_secs
        && w > MAX_POST_CHECK_WAIT_SECS
    {
        return Err(LabError::invalid(
            format!("post_check_wait_secs cannot exceed {MAX_POST_CHECK_WAIT_SECS}"),
            None,
        )
        .on_field(&format!("{field_prefix}.post_check_wait_secs")));
    }
    Ok(())
}

fn validate_guided(
    guided: &GuidedSpec,
    require_non_empty: bool,
    field_prefix: &str,
) -> LabResult<()> {
    if require_non_empty && guided.steps.is_empty() {
        return Err(
            LabError::invalid("guided mode requires at least one step", None)
                .on_field(&format!("{field_prefix}.steps")),
        );
    }
    if guided.steps.len() > MAX_GUIDED_STEPS {
        return Err(LabError::invalid(
            format!("guided checklist cannot exceed {MAX_GUIDED_STEPS} steps"),
            None,
        )
        .on_field(&format!("{field_prefix}.steps")));
    }
    for (idx, step) in guided.steps.iter().enumerate() {
        if step.trim().is_empty() {
            return Err(
                LabError::invalid(format!("guided step {idx} cannot be empty"), None)
                    .on_field(&format!("{field_prefix}.steps[{idx}]")),
            );
        }
        if step.chars().count() > MAX_GUIDED_STEP_CHARS {
            return Err(LabError::invalid(
                format!("guided step {idx} exceeds {MAX_GUIDED_STEP_CHARS} characters"),
                None,
            )
            .on_field(&format!("{field_prefix}.steps[{idx}]")));
        }
    }
    Ok(())
}

fn validate_artifact(artifact: &PackArtifactSpec, field_prefix: &str) -> LabResult<()> {
    if artifact.max_bytes == 0 || artifact.max_bytes > MAX_PACK_ARTIFACT_BYTES {
        return Err(LabError::invalid(
            format!("artifact max_bytes must be between 1 and {MAX_PACK_ARTIFACT_BYTES} (2 GiB)"),
            None,
        )
        .on_field(&format!("{field_prefix}.max_bytes")));
    }
    if let Some(url) = artifact.default_url.as_deref() {
        let trimmed = url.trim();
        if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
            return Err(LabError::invalid(
                "artifact default_url must start with 'https://' or 'http://'",
                None,
            )
            .on_field(&format!("{field_prefix}.default_url")));
        }
    }
    if let Some(name) = artifact.fallback_filename.as_deref() {
        validate_safe_filename(name, &format!("{field_prefix}.fallback_filename"))?;
    }
    if let Some(pin) = artifact.sha256_pin.as_deref() {
        validate_sha256_hex(pin, &format!("{field_prefix}.sha256_pin"))?;
    }
    Ok(())
}

fn validate_logs(
    logs: &LogCollectorSpec,
    os: OsFamily,
    default_shell: Option<PackShell>,
    field_prefix: &str,
) -> LabResult<()> {
    for (idx, rule) in logs.paths.iter().enumerate() {
        let pf = format!("{field_prefix}.paths[{idx}]");
        if rule.root.trim().is_empty() {
            return Err(
                LabError::invalid("log path rule root cannot be empty", None)
                    .on_field(&format!("{pf}.root")),
            );
        }
        if let Some(depth) = rule.max_depth
            && depth == 0
        {
            return Err(
                LabError::invalid("log path rule max_depth must be at least 1", None)
                    .on_field(&format!("{pf}.max_depth")),
            );
        }
        if let Some(pat) = rule.path_regex.as_deref() {
            validate_regex(pat, &format!("{pf}.path_regex"))?;
        }
    }

    if let Some(native) = &logs.native {
        if let Some(win) = &native.windows_event_log {
            let pf = format!("{field_prefix}.native.windows_event_log");
            if os != OsFamily::Windows {
                return Err(LabError::invalid(
                    "windows_event_log collector is only valid under os.windows",
                    None,
                )
                .on_field(&pf));
            }
            if let Some(out) = win.output_file.as_deref() {
                validate_relative_zip_path(out, &format!("{pf}.output_file"))?;
            }
            if let Some(pat) = win.msi_match_regex.as_deref() {
                validate_regex(pat, &format!("{pf}.msi_match_regex"))?;
            }
            if win.max_events_per_source == 0 {
                return Err(
                    LabError::invalid("max_events_per_source must be at least 1", None)
                        .on_field(&format!("{pf}.max_events_per_source")),
                );
            }
        }
        if let Some(jd) = &native.journald {
            let pf = format!("{field_prefix}.native.journald");
            if os != OsFamily::Linux {
                return Err(LabError::invalid(
                    "journald collector is only valid under os.linux",
                    None,
                )
                .on_field(&pf));
            }
            if jd.unit_patterns.is_empty() || jd.unit_patterns.iter().any(|u| u.trim().is_empty()) {
                return Err(LabError::invalid(
                    "journald unit_patterns must contain at least one non-empty pattern",
                    None,
                )
                .on_field(&format!("{pf}.unit_patterns")));
            }
            if jd.max_lines_per_unit == 0 {
                return Err(
                    LabError::invalid("max_lines_per_unit must be at least 1", None)
                        .on_field(&format!("{pf}.max_lines_per_unit")),
                );
            }
        }
        if let Some(mac) = &native.macos_unified_log {
            let pf = format!("{field_prefix}.native.macos_unified_log");
            if os != OsFamily::MacOs {
                return Err(LabError::invalid(
                    "macos_unified_log collector is only valid under os.mac_os",
                    None,
                )
                .on_field(&pf));
            }
            if let Some(out) = mac.output_file.as_deref() {
                validate_relative_zip_path(out, &format!("{pf}.output_file"))?;
            }
            if mac.predicate.trim().is_empty() {
                return Err(
                    LabError::invalid("macos_unified_log predicate cannot be empty", None)
                        .on_field(&format!("{pf}.predicate")),
                );
            }
            if mac.last.trim().is_empty() {
                return Err(LabError::invalid(
                    "macos_unified_log last window cannot be empty",
                    None,
                )
                .on_field(&format!("{pf}.last")));
            }
            if mac.max_bytes == 0 {
                return Err(LabError::invalid(
                    "macos_unified_log max_bytes must be at least 1",
                    None,
                )
                .on_field(&format!("{pf}.max_bytes")));
            }
        }
    }

    if let Some(script) = &logs.script {
        validate_hook(script, os, default_shell, &format!("{field_prefix}.script"))?;
    }

    Ok(())
}

fn validate_os_pack_spec(spec: &OsPackSpec, os: OsFamily, field_prefix: &str) -> LabResult<()> {
    if let Some(shell) = spec.shell
        && !shell.is_compatible_with(os)
    {
        return Err(LabError::invalid(
            format!(
                "shell '{}' is not compatible with target OS '{os:?}'",
                shell.as_str()
            ),
            None,
        )
        .on_field(&format!("{field_prefix}.shell")));
    }

    if let Some(artifact) = &spec.artifact {
        validate_artifact(artifact, &format!("{field_prefix}.artifact"))?;
    }

    match spec.mode {
        PackMode::Automatic => {
            let Some(install) = &spec.install else {
                return Err(LabError::invalid(
                    format!("{field_prefix} uses automatic mode and must define an install hook"),
                    None,
                )
                .on_field(&format!("{field_prefix}.install")));
            };
            if install.needs_artifact {
                let has_artifact = spec
                    .artifact
                    .as_ref()
                    .is_some_and(|a| a.default_source != ArtifactSource::None);
                if !has_artifact {
                    return Err(LabError::invalid(
                        format!(
                            "{field_prefix}.install sets needs_artifact = true without an artifact source"
                        ),
                        Some("Configure [os.<family>.artifact] with default_source = \"download\" or \"upload\"."),
                    )
                    .on_field(&format!("{field_prefix}.artifact")));
                }
            }
        }
        PackMode::Guided => {
            let Some(guided) = &spec.guided else {
                return Err(LabError::invalid(
                    format!("{field_prefix} uses guided mode and must define guided steps"),
                    None,
                )
                .on_field(&format!("{field_prefix}.guided")));
            };
            validate_guided(guided, true, &format!("{field_prefix}.guided"))?;
        }
        PackMode::Off => {}
    }

    if let Some(install) = &spec.install {
        validate_hook(install, os, spec.shell, &format!("{field_prefix}.install"))?;
    }
    if let Some(health) = &spec.health_check {
        validate_hook(
            health,
            os,
            spec.shell,
            &format!("{field_prefix}.health_check"),
        )?;
    }
    if let Some(gen_hook) = &spec.pre_image_generalize {
        validate_hook(
            gen_hook,
            os,
            spec.shell,
            &format!("{field_prefix}.pre_image_generalize"),
        )?;
    }
    if let Some(uninstall) = &spec.uninstall {
        validate_hook(
            uninstall,
            os,
            spec.shell,
            &format!("{field_prefix}.uninstall"),
        )?;
    }
    if let Some(guided) = &spec.guided {
        validate_guided(guided, false, &format!("{field_prefix}.guided"))?;
    }
    if let Some(logs) = &spec.logs {
        validate_logs(logs, os, spec.shell, &format!("{field_prefix}.logs"))?;
    }

    Ok(())
}

fn validate_manifest_header(
    kind: &str,
    schema_version: u32,
    slug: &str,
    name: &str,
    version: &str,
    category: &str,
) -> LabResult<()> {
    if schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(LabError::invalid(
            format!(
                "unsupported {kind} schema_version {schema_version} (expected {MANIFEST_SCHEMA_VERSION})"
            ),
            None,
        )
        .on_field("schema_version"));
    }
    validate_slug(slug)?;
    if name.trim().is_empty() || name.len() > 128 {
        return Err(
            LabError::invalid(format!("{kind} name must be 1 to 128 characters"), None)
                .on_field("name"),
        );
    }
    if version.trim().is_empty() || version.len() > 64 {
        return Err(
            LabError::invalid(format!("{kind} version must be 1 to 64 characters"), None)
                .on_field("version"),
        );
    }
    if category.trim().is_empty() || category.len() > 64 {
        return Err(
            LabError::invalid(format!("{kind} category must be 1 to 64 characters"), None)
                .on_field("category"),
        );
    }
    Ok(())
}

impl PackManifest {
    /// Perform strict structural and semantic validation on this pack manifest.
    pub fn validate(&self) -> LabResult<()> {
        validate_manifest_header(
            "pack",
            self.schema_version,
            &self.slug,
            &self.name,
            &self.version,
            &self.category,
        )?;

        validate_param_list(&self.params, "params", true)?;
        validate_install_options(&self.install_options)?;

        for (os, prefix, spec) in self.os.entries() {
            if let Some(spec) = spec {
                validate_os_pack_spec(spec, os, prefix)?;
            }
        }

        let mut seen_actions = HashSet::with_capacity(self.actions.len());
        for (idx, action) in self.actions.iter().enumerate() {
            let pf = format!("actions[{idx}]");
            validate_slug(&action.slug).map_err(|e| e.on_field(&format!("{pf}.slug")))?;
            if !seen_actions.insert(action.slug.as_str()) {
                return Err(LabError::invalid(
                    format!("duplicate action slug '{}'", action.slug),
                    None,
                )
                .on_field(&format!("{pf}.slug")));
            }
            if action.label.trim().is_empty() {
                return Err(LabError::invalid("action label cannot be empty", None)
                    .on_field(&format!("{pf}.label")));
            }
            validate_param_list(&action.params, &format!("{pf}.params"), false)?;

            let mut hook_count = 0usize;
            for (os, os_key, hook) in action.os.entries() {
                if let Some(hook) = hook {
                    hook_count += 1;
                    validate_hook(hook, os, None, &format!("{pf}.os.{os_key}"))?;
                }
            }
            if hook_count == 0 {
                return Err(LabError::invalid(
                    format!(
                        "action '{}' must define at least one OS script",
                        action.slug
                    ),
                    None,
                )
                .on_field(&format!("{pf}.os")));
            }
        }

        Ok(())
    }
}

impl RunbookManifest {
    /// Perform strict structural and semantic validation on this runbook manifest.
    pub fn validate(&self) -> LabResult<()> {
        validate_manifest_header(
            "runbook",
            self.schema_version,
            &self.slug,
            &self.name,
            &self.version,
            &self.category,
        )?;

        validate_param_list(&self.params, "params", true)?;

        let mut hook_count = 0usize;
        for (os, os_key, hook) in self.os.entries() {
            if let Some(hook) = hook {
                hook_count += 1;
                validate_hook(hook, os, None, &format!("os.{os_key}"))?;
            }
        }
        if hook_count == 0 {
            return Err(
                LabError::invalid("runbook must define at least one OS script", None)
                    .on_field("os"),
            );
        }

        Ok(())
    }
}

/// Convert a validated JSON parameter or option value into its environment-variable string form.
pub fn json_value_to_env_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(b) => {
            if *b {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn is_empty_json_value(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

/// Validate non-secret parameter values and secret parameter values against a [`ParamDef`] list.
///
/// When `target_os` is `Some(os)`, enforces `required` only for parameters applicable to `os`
/// (`os_only.is_empty() || os_only.contains(&os)`). When `target_os` is `None` (profile save),
/// checks all non-OS-restricted required parameters and validates every provided value's type,
/// enum membership, regex `pattern`, and `requires_param` dependency.
pub fn validate_bound_params(
    defs: &[ParamDef],
    params: &BTreeMap<String, serde_json::Value>,
    secrets_present: &BTreeSet<String>,
    new_secret_values: &BTreeMap<String, String>,
    target_os: Option<OsFamily>,
    require_all_required: bool,
) -> LabResult<()> {
    let by_key: HashMap<&str, &ParamDef> = defs.iter().map(|d| (d.key.as_str(), d)).collect();

    // Reject unknown keys in params or secrets.
    for key in params.keys() {
        let Some(def) = by_key.get(key.as_str()) else {
            return Err(LabError::invalid(
                format!("unknown parameter '{key}'"),
                Some("Remove the unknown parameter key or update the manifest."),
            )
            .on_field(&format!("params.{key}")));
        };
        if def.kind == ParamKind::Secret {
            return Err(LabError::invalid(
                format!("secret parameter '{key}' must be supplied under 'secrets', not 'params'"),
                None,
            )
            .on_field(&format!("params.{key}")));
        }
    }
    for (key, val) in new_secret_values {
        let Some(def) = by_key.get(key.as_str()) else {
            return Err(
                LabError::invalid(format!("unknown secret parameter '{key}'"), None)
                    .on_field(&format!("secrets.{key}")),
            );
        };
        if def.kind != ParamKind::Secret {
            return Err(LabError::invalid(
                format!("parameter '{key}' is not a secret; supply it under 'params'"),
                None,
            )
            .on_field(&format!("secrets.{key}")));
        }
        if let Some(pat) = def.pattern.as_deref() {
            let re = validate_regex(pat, &format!("secrets.{key}"))?;
            if !val.is_empty() && !re.is_match(val) {
                return Err(LabError::invalid(
                    format!("secret parameter '{key}' does not match required pattern"),
                    None,
                )
                .on_field(&format!("secrets.{key}")));
            }
        }
    }

    // Track which keys have a non-empty bound value (including defaults).
    let mut active_keys: BTreeSet<&str> = BTreeSet::new();
    for def in defs {
        if def.kind == ParamKind::Secret {
            if secrets_present.contains(&def.key)
                || new_secret_values
                    .get(&def.key)
                    .is_some_and(|v| !v.trim().is_empty())
            {
                active_keys.insert(def.key.as_str());
            }
            continue;
        }
        if let Some(val) = params.get(&def.key) {
            if !is_empty_json_value(val) {
                let re = def
                    .pattern
                    .as_deref()
                    .map(|p| validate_regex(p, &format!("params.{}", def.key)))
                    .transpose()?;
                validate_value_for_kind(
                    val,
                    def.kind,
                    &def.values,
                    re.as_ref(),
                    "value",
                    def.effective_scrub(),
                    &format!("params.{}", def.key),
                )?;
                active_keys.insert(def.key.as_str());
            }
        } else if let Some(default_val) = &def.default
            && !is_empty_json_value(default_val)
        {
            active_keys.insert(def.key.as_str());
        }
    }

    for def in defs {
        let applies_to_os = match target_os {
            Some(os) => def.os_only.is_empty() || def.os_only.contains(&os),
            None => def.os_only.is_empty(),
        };
        if require_all_required
            && def.required
            && applies_to_os
            && !active_keys.contains(def.key.as_str())
        {
            let field = if def.kind == ParamKind::Secret {
                format!("secrets.{}", def.key)
            } else {
                format!("params.{}", def.key)
            };
            return Err(LabError::invalid(
                format!("required parameter '{}' is missing", def.key),
                Some("Provide a value for this required parameter."),
            )
            .on_field(&field));
        }
        if active_keys.contains(def.key.as_str())
            && let Some(req) = def.requires_param.as_deref()
            && !active_keys.contains(req)
        {
            return Err(LabError::invalid(
                format!(
                    "parameter '{}' requires parameter '{req}' to also be set",
                    def.key
                ),
                None,
            )
            .on_field(&format!("params.{}", def.key)));
        }
    }
    Ok(())
}

/// Validate install-time option values against [`InstallOptionDef`] for `os` and return the
/// resolved `(options_map, defer_start)` pair.
pub fn resolve_install_options(
    defs: &[InstallOptionDef],
    provided: &BTreeMap<String, serde_json::Value>,
    os: OsFamily,
) -> LabResult<(BTreeMap<String, serde_json::Value>, bool)> {
    let by_key: HashMap<&str, &InstallOptionDef> =
        defs.iter().map(|d| (d.key.as_str(), d)).collect();
    for key in provided.keys() {
        let Some(def) = by_key.get(key.as_str()) else {
            return Err(
                LabError::invalid(format!("unknown install option '{key}'"), None)
                    .on_field(&format!("options.{key}")),
            );
        };
        if !def.os_only.is_empty() && !def.os_only.contains(&os) {
            return Err(LabError::invalid(
                format!("install option '{key}' is not supported on {os:?}"),
                None,
            )
            .on_field(&format!("options.{key}")));
        }
    }

    let mut resolved = BTreeMap::new();
    let mut defer_start = false;
    for def in defs {
        if !def.os_only.is_empty() && !def.os_only.contains(&os) {
            continue;
        }
        let val = match provided.get(&def.key) {
            Some(v) => {
                validate_value_for_kind(
                    v,
                    def.kind,
                    &def.values,
                    None,
                    "value",
                    false,
                    &format!("options.{}", def.key),
                )?;
                v.clone()
            }
            None => match &def.default {
                Some(d) => d.clone(),
                None => continue,
            },
        };
        if def.defer_start && val == serde_json::Value::Bool(true) {
            defer_start = true;
        }
        resolved.insert(def.key.clone(), val);
    }
    Ok((resolved, defer_start))
}

/// Validate per-OS profile overrides (`PackOsOverrides`).
pub fn validate_os_overrides(overrides: &PackOsOverrides) -> LabResult<()> {
    for (prefix, ov) in [
        ("os_overrides.windows", overrides.windows.as_ref()),
        ("os_overrides.linux", overrides.linux.as_ref()),
        ("os_overrides.mac_os", overrides.mac_os.as_ref()),
    ] {
        let Some(ov) = ov else { continue };
        if let Some(url) = ov.download_url.as_deref() {
            let trimmed = url.trim();
            if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
                return Err(LabError::invalid(
                    "download_url must start with 'https://' or 'http://'",
                    None,
                )
                .on_field(&format!("{prefix}.download_url")));
            }
        }
        if let Some(steps) = &ov.guided_steps {
            let spec = GuidedSpec {
                steps: steps.clone(),
            };
            validate_guided(
                &spec,
                ov.mode == Some(PackMode::Guided),
                &format!("{prefix}.guided_steps"),
            )?;
        }
    }
    Ok(())
}
