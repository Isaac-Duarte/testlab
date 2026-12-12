use crate::OsFamily;

use super::*;

const REFERENCE_PACK_TOML: &str =
    include_str!("../../../../docs/examples/endpoint-agent.pack.toml");

#[test]
fn reference_endpoint_agent_pack_parses_validates_and_roundtrips() {
    let manifest = PackManifest::from_toml(REFERENCE_PACK_TOML)
        .expect("reference Acme Endpoint Agent pack TOML should parse");
    manifest
        .validate()
        .expect("reference Acme Endpoint Agent pack should pass validation");

    assert_eq!(manifest.schema_version, 1);
    assert_eq!(manifest.slug, "endpoint-agent");
    assert_eq!(manifest.name, "Acme Endpoint Agent");
    assert_eq!(manifest.version, "1.0.0");
    assert_eq!(manifest.category, "endpoint-agent");
    assert!(manifest.health.on_revert);
    assert!(!manifest.health.on_boot);
    assert!(manifest.requires_profile());

    // Parameters: tenant, reg_code, device_group, proxy, proxy_test_ip
    assert_eq!(manifest.params.len(), 5);
    assert_eq!(manifest.params[0].key, "tenant");
    assert!(manifest.params[0].required);
    assert!(manifest.params[0].effective_scrub());
    assert!(!manifest.params[0].member_visible);

    assert_eq!(manifest.params[1].key, "reg_code");
    assert_eq!(manifest.params[1].kind, ParamKind::Secret);
    assert!(manifest.params[1].effective_scrub());

    assert_eq!(manifest.params[4].key, "proxy_test_ip");
    assert_eq!(manifest.params[4].os_only, vec![OsFamily::Linux]);
    assert_eq!(manifest.params[4].requires_param.as_deref(), Some("proxy"));

    // Install options: start_on_first_boot (Windows, defer_start = true)
    assert_eq!(manifest.install_options.len(), 1);
    let opt = &manifest.install_options[0];
    assert_eq!(opt.key, "start_on_first_boot");
    assert_eq!(opt.kind, ParamKind::Bool);
    assert_eq!(opt.default, Some(serde_json::Value::Bool(false)));
    assert_eq!(opt.os_only, vec![OsFamily::Windows]);
    assert!(opt.defer_start);

    // Supported OSes
    assert_eq!(
        manifest.os.supported_os(),
        vec![OsFamily::Windows, OsFamily::Linux, OsFamily::MacOs]
    );

    // Windows spec
    let win = manifest.os.get(OsFamily::Windows).unwrap();
    assert_eq!(win.mode, PackMode::Automatic);
    assert_eq!(win.shell, Some(PackShell::Powershell));
    let win_art = win.artifact.as_ref().unwrap();
    assert_eq!(win_art.default_source, ArtifactSource::Download);
    assert_eq!(win_art.magic_check, MagicCheck::Msi);
    assert_eq!(win_art.cache_ttl_hours, 24);
    assert!(win.install.as_ref().unwrap().needs_artifact);
    assert!(win.health_check.is_some());
    assert!(win.uninstall.is_some());
    assert_eq!(win.guided.as_ref().unwrap().steps.len(), 3);
    let win_logs = win.logs.as_ref().unwrap();
    assert_eq!(win_logs.paths.len(), 3);
    assert!(
        win_logs
            .native
            .as_ref()
            .and_then(|n| n.windows_event_log.as_ref())
            .is_some()
    );

    // Linux spec + pre_image_generalize + journald
    let linux = manifest.os.get(OsFamily::Linux).unwrap();
    assert_eq!(linux.mode, PackMode::Automatic);
    assert_eq!(linux.shell, Some(PackShell::Sh));
    assert_eq!(
        linux.artifact.as_ref().unwrap().magic_check,
        MagicCheck::ElfOrScript
    );
    assert!(linux.pre_image_generalize.is_some());
    let linux_logs = linux.logs.as_ref().unwrap();
    assert_eq!(linux_logs.paths.len(), 3);
    assert!(
        linux_logs
            .native
            .as_ref()
            .and_then(|n| n.journald.as_ref())
            .is_some()
    );

    // macOS spec + unified log
    let mac = manifest.os.get(OsFamily::MacOs).unwrap();
    assert_eq!(mac.mode, PackMode::Automatic);
    assert_eq!(mac.shell, Some(PackShell::Sh));
    assert_eq!(
        mac.artifact.as_ref().unwrap().magic_check,
        MagicCheck::PkgXar
    );
    let mac_logs = mac.logs.as_ref().unwrap();
    assert_eq!(mac_logs.paths.len(), 5);
    assert!(
        mac_logs
            .native
            .as_ref()
            .and_then(|n| n.macos_unified_log.as_ref())
            .is_some()
    );

    // Day-2 actions
    assert_eq!(manifest.actions.len(), 2);
    assert_eq!(manifest.actions[0].slug, "restart");
    assert!(manifest.actions[0].recheck_health);
    assert_eq!(manifest.actions[0].os.supported_os().len(), 3);
    assert_eq!(manifest.actions[1].slug, "toggle-debug-logging");
    assert_eq!(manifest.actions[1].params.len(), 1);
    assert_eq!(manifest.actions[1].params[0].kind, ParamKind::Enum);
    assert_eq!(
        manifest.actions[1].params[0].values,
        vec!["info".to_owned(), "debug".to_owned()]
    );

    // TOML roundtrip preserves the full manifest cleanly.
    let serialized = manifest.to_toml().expect("to_toml should succeed");
    let reparsed = PackManifest::from_toml(&serialized).expect("reparse should succeed");
    reparsed.validate().expect("reparsed should validate");
    assert_eq!(reparsed, manifest);

    // Member sanitization clears all script bodies.
    let sanitized = manifest.sanitized_for_member();
    assert!(
        sanitized
            .os
            .windows
            .as_ref()
            .unwrap()
            .install
            .as_ref()
            .unwrap()
            .script
            .is_empty()
    );
    assert!(
        sanitized
            .os
            .linux
            .as_ref()
            .unwrap()
            .pre_image_generalize
            .as_ref()
            .unwrap()
            .script
            .is_empty()
    );
    assert!(
        sanitized.actions[0]
            .os
            .linux
            .as_ref()
            .unwrap()
            .script
            .is_empty()
    );
}

#[test]
fn slug_and_param_key_validation() {
    assert!(validate_slug("a").is_ok());
    assert!(validate_slug("agent-v2-0").is_ok());
    assert!(validate_slug(&"a".repeat(MAX_SLUG_LEN)).is_ok());
    assert!(validate_slug("").is_err());
    assert!(validate_slug("-leading").is_err());
    assert!(validate_slug("UpperCase").is_err());
    assert!(validate_slug("has_underscore").is_err());
    assert!(validate_slug(&"a".repeat(MAX_SLUG_LEN + 1)).is_err());

    assert!(validate_param_key("a").is_ok());
    assert!(validate_param_key("api_key_2").is_ok());
    assert!(validate_param_key(&"a".repeat(MAX_PARAM_KEY_LEN)).is_ok());
    assert!(validate_param_key("").is_err());
    assert!(validate_param_key("1digit_first").is_err());
    assert!(validate_param_key("_leading").is_err());
    assert!(validate_param_key("has-hyphen").is_err());
    assert!(validate_param_key("CamelCase").is_err());
    assert!(validate_param_key(&"a".repeat(MAX_PARAM_KEY_LEN + 1)).is_err());
}

#[test]
fn pack_manifest_validation_rejects_bad_inputs() {
    let base_toml = r#"
schema_version = 1
slug = "sysmon"
name = "Sysmon"

[os.windows]
mode = "automatic"
shell = "powershell"

[os.windows.install]
script = "Write-Output 'ok'"
"#;
    let base = PackManifest::from_toml(base_toml).unwrap();
    assert!(base.validate().is_ok());
    assert!(!base.requires_profile());

    // Unsupported schema_version
    let mut bad = base.clone();
    bad.schema_version = 2;
    assert_eq!(bad.validate().unwrap_err().field(), Some("schema_version"));

    // Secret with default value or member_visible
    let mut bad = base.clone();
    bad.params.push(ParamDef {
        key: "api_key".into(),
        label: "API key".into(),
        kind: ParamKind::Secret,
        required: true,
        scrub: true,
        member_visible: false,
        allow_type_secret: false,
        default: Some(serde_json::json!("leaked")),
        values: vec![],
        pattern: None,
        os_only: vec![],
        requires_param: None,
        help_md: None,
    });
    assert!(bad.validate().is_err());

    bad.params[0].default = None;
    bad.params[0].member_visible = true;
    assert!(bad.validate().is_err());

    // Invalid regex pattern
    let mut bad = base.clone();
    bad.params.push(ParamDef {
        key: "host".into(),
        label: "Host".into(),
        kind: ParamKind::String,
        required: false,
        scrub: false,
        member_visible: false,
        allow_type_secret: false,
        default: None,
        values: vec![],
        pattern: Some("[unclosed".into()),
        os_only: vec![],
        requires_param: None,
        help_md: None,
    });
    assert!(bad.validate().is_err());

    // allow_type_secret on a non-secret parameter is rejected
    let mut bad = base.clone();
    bad.params.push(ParamDef {
        key: "username".into(),
        label: "Username".into(),
        kind: ParamKind::String,
        required: false,
        scrub: false,
        member_visible: false,
        allow_type_secret: true,
        default: None,
        values: vec![],
        pattern: None,
        os_only: vec![],
        requires_param: None,
        help_md: None,
    });
    assert_eq!(
        bad.validate().unwrap_err().field(),
        Some("params[0].allow_type_secret")
    );

    // Incompatible shell for OS
    let mut bad = base.clone();
    bad.os.windows.as_mut().unwrap().shell = Some(PackShell::Sh);
    assert!(bad.validate().is_err());

    // Action with secret parameter is rejected
    let mut bad = base.clone();
    bad.actions.push(PackActionDef {
        slug: "rotate".into(),
        label: "Rotate".into(),
        description: String::new(),
        confirm: false,
        requires_installed: true,
        recheck_health: false,
        params: vec![ParamDef {
            key: "token".into(),
            label: "Token".into(),
            kind: ParamKind::Secret,
            required: true,
            scrub: true,
            member_visible: false,
            allow_type_secret: false,
            default: None,
            values: vec![],
            pattern: None,
            os_only: vec![],
            requires_param: None,
            help_md: None,
        }],
        os: OsHookSpecs {
            windows: Some(PackHookSpec {
                shell: Some(PackShell::Powershell),
                timeout_secs: Some(60),
                post_check_wait_secs: None,
                needs_artifact: false,
                script: "Write-Output 'ok'".into(),
            }),
            linux: None,
            mac_os: None,
        },
    });
    assert!(bad.validate().is_err());

    // Cross-OS native log collector rejected
    let mut bad = base;
    bad.os.windows.as_mut().unwrap().logs = Some(LogCollectorSpec {
        paths: vec![],
        native: Some(NativeLogCollector {
            windows_event_log: None,
            journald: Some(JournaldLogSpec {
                unit_patterns: vec!["*test*".into()],
                max_lines_per_unit: 1000,
            }),
            macos_unified_log: None,
        }),
        script: None,
    });
    assert!(bad.validate().is_err());
}

#[test]
fn runbook_manifest_parses_validates_and_roundtrips() {
    let toml_src = r#"
schema_version = 1
slug = "net-diag"
name = "Network Diagnostics"
category = "diagnostics"
description = "Capture routing and DNS diagnostics."
safety_snapshot = true
confirm = false
collect_bundle = true

[[params]]
key = "target_host"
label = "Target host"
kind = "string"
required = true
default = "example.com"
pattern = "^[a-zA-Z0-9.-]+$"

[[params]]
key = "probe_token"
label = "Probe token"
kind = "secret"
required = false

[os.linux]
shell = "sh"
timeout_secs = 120
script = '''
set -eu
ip route > "$LAB_BUNDLE_DIR/routes.txt"
printf '{"ok":true}\n' > "$LAB_RESULT_FILE"
'''
"#;
    let runbook = RunbookManifest::from_toml(toml_src).unwrap();
    runbook.validate().unwrap();
    assert!(runbook.safety_snapshot);
    assert!(runbook.collect_bundle);
    assert_eq!(runbook.os.supported_os(), vec![OsFamily::Linux]);

    let roundtrip = RunbookManifest::from_toml(&runbook.to_toml().unwrap()).unwrap();
    assert_eq!(roundtrip, runbook);

    let sanitized = runbook.sanitized_for_member();
    assert!(sanitized.os.linux.as_ref().unwrap().script.is_empty());
}

#[test]
fn structured_health_result_enforces_caps() {
    let ok_json = r#"{
        "state": "installed",
        "healthy": true,
        "version": "1.2.3",
        "summary": "Service is running.",
        "deferred_cleared": true,
        "checks": [
            { "name": "Service", "status": "ok", "detail": "Running" }
        ]
    }"#;
    let parsed = StructuredHealthResult::from_json_bounded(ok_json).unwrap();
    assert_eq!(parsed.state, HealthState::Installed);
    assert!(parsed.healthy);
    assert!(parsed.deferred_cleared);
    assert_eq!(parsed.checks.len(), 1);

    // Exceeds 32 checks cap
    let too_many = StructuredHealthResult {
        state: HealthState::Installed,
        healthy: true,
        version: None,
        summary: None,
        deferred_cleared: false,
        details: None,
        checks: (0..=MAX_HEALTH_CHECKS)
            .map(|i| HealthCheckItem {
                name: format!("check-{i}"),
                status: HealthCheckStatus::Ok,
                detail: None,
            })
            .collect(),
    };
    assert_eq!(too_many.validate().unwrap_err().field(), Some("checks"));

    // Exceeds 64 KiB JSON cap
    let oversized = StructuredHealthResult {
        state: HealthState::Installed,
        healthy: true,
        version: None,
        summary: Some("x".repeat(MAX_HEALTH_JSON_BYTES + 1)),
        deferred_cleared: false,
        details: None,
        checks: vec![],
    };
    assert!(oversized.validate().is_err());

    let raw_oversized = format!(
        "{{\"state\":\"installed\",\"healthy\":true,\"summary\":\"{}\"}}",
        "a".repeat(MAX_HEALTH_JSON_BYTES)
    );
    assert!(StructuredHealthResult::from_json_bounded(&raw_oversized).is_err());
}

#[test]
fn rejects_windows_drive_letters_control_chars_and_whitespace_in_paths_and_filenames() {
    let base_toml = r#"
schema_version = 1
slug = "path-test"
name = "Path Test"

[os.windows]
mode = "automatic"
shell = "powershell"

[os.windows.artifact]
default_source = "upload"
fallback_filename = "installer.msi"

[os.windows.install]
script = "Write-Output 'ok'"
"#;
    let base = PackManifest::from_toml(base_toml).unwrap();
    base.validate().unwrap();

    // Unsafe output_file values (Windows drive traversal and control characters).
    for bad_path in [
        "C:/Windows/System32/evil.txt",
        "C:evil.txt",
        "Event Log/bad\nname.txt",
        "Event Log/bad\rname.txt",
        "Event Log/bad\x7fname.txt",
        "\x01events.txt",
        "../escape.txt",
    ] {
        let mut m = base.clone();
        m.os.windows.as_mut().unwrap().logs = Some(LogCollectorSpec {
            paths: vec![],
            native: Some(NativeLogCollector {
                windows_event_log: Some(WindowsEventLogSpec {
                    output_file: Some(bad_path.into()),
                    max_events_per_source: 100,
                    ..WindowsEventLogSpec::default()
                }),
                journald: None,
                macos_unified_log: None,
            }),
            script: None,
        });
        let err = m
            .validate()
            .expect_err(&format!("expected output_file {bad_path:?} to be rejected"));
        assert_eq!(
            err.field(),
            Some("os.windows.logs.native.windows_event_log.output_file")
        );
    }

    // Unsafe fallback_filename values (drive prefix, whitespace, control chars).
    for bad_name in [
        "C:evil.msi",
        "   ",
        " leading.msi",
        "trailing.msi ",
        "a\nb.msi",
        "a\rb.msi",
        "a\x7fb.msi",
        "a/b.msi",
    ] {
        let mut m = base.clone();
        m.os.windows
            .as_mut()
            .unwrap()
            .artifact
            .as_mut()
            .unwrap()
            .fallback_filename = Some(bad_name.into());
        let err = m.validate().expect_err(&format!(
            "expected fallback_filename {bad_name:?} to be rejected"
        ));
        assert_eq!(err.field(), Some("os.windows.artifact.fallback_filename"));
    }
}

#[test]
fn validate_bound_params_redacts_scrubbed_values_and_uses_value_wording() {
    use std::collections::{BTreeMap, BTreeSet};

    let defs = vec![
        ParamDef {
            key: "tenant".into(),
            label: "Tenant".into(),
            kind: ParamKind::String,
            required: true,
            scrub: true,
            member_visible: false,
            allow_type_secret: false,
            default: None,
            values: vec![],
            pattern: Some("^[a-z0-9-]+$".into()),
            os_only: vec![],
            requires_param: None,
            help_md: None,
        },
        ParamDef {
            key: "hostname".into(),
            label: "Hostname".into(),
            kind: ParamKind::String,
            required: false,
            scrub: false,
            member_visible: true,
            allow_type_secret: false,
            default: None,
            values: vec![],
            pattern: Some("^[a-z0-9.-]+$".into()),
            os_only: vec![],
            requires_param: None,
            help_md: None,
        },
        ParamDef {
            key: "mode".into(),
            label: "Mode".into(),
            kind: ParamKind::Enum,
            required: false,
            scrub: false,
            member_visible: true,
            allow_type_secret: false,
            default: None,
            values: vec!["fast".into(), "safe".into()],
            pattern: None,
            os_only: vec![],
            requires_param: None,
            help_md: None,
        },
    ];

    // Scrubbed string regex mismatch must NOT leak the sensitive value or say "default value".
    let mut params = BTreeMap::new();
    params.insert("tenant".into(), serde_json::json!("TOP_SECRET_TENANT!"));
    let err = validate_bound_params(
        &defs,
        &params,
        &BTreeSet::new(),
        &BTreeMap::new(),
        None,
        true,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        !msg.contains("TOP_SECRET_TENANT!"),
        "scrubbed value leaked: {msg}"
    );
    assert!(!msg.contains("default value"), "wrong wording: {msg}");
    assert_eq!(err.field(), Some("params.tenant"));

    // Non-scrubbed string mismatch uses "value" (not "default value").
    let mut params = BTreeMap::new();
    params.insert("tenant".into(), serde_json::json!("acme-corp"));
    params.insert("hostname".into(), serde_json::json!("BAD HOST"));
    let err = validate_bound_params(
        &defs,
        &params,
        &BTreeSet::new(),
        &BTreeMap::new(),
        None,
        true,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("default value"), "wrong wording: {msg}");
    assert!(msg.contains("value"), "expected 'value' wording: {msg}");

    // Non-default enum mismatch in resolve_install_options uses "value" (not "default value").
    let opt_defs = vec![InstallOptionDef {
        key: "channel".into(),
        label: "Channel".into(),
        kind: ParamKind::Enum,
        default: Some(serde_json::json!("stable")),
        values: vec!["stable".into(), "beta".into()],
        os_only: vec![],
        defer_start: false,
        help_md: None,
    }];
    let mut provided = BTreeMap::new();
    provided.insert("channel".into(), serde_json::json!("nightly"));
    let err = resolve_install_options(&opt_defs, &provided, OsFamily::Linux).unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("default value"), "wrong wording: {msg}");
    assert!(msg.contains("value"), "expected 'value' wording: {msg}");
}

#[test]
fn requires_param_detects_cycles_and_allows_acyclic_chains() {
    let base_toml = r#"
schema_version = 1
slug = "cycle-test"
name = "Cycle Test"

[os.linux]
mode = "automatic"
shell = "sh"

[os.linux.install]
script = "echo ok"
"#;
    let base = PackManifest::from_toml(base_toml).unwrap();
    let make_param = |key: &str, req: Option<&str>| ParamDef {
        key: key.into(),
        label: key.into(),
        kind: ParamKind::String,
        required: false,
        scrub: false,
        member_visible: true,
        allow_type_secret: false,
        default: None,
        values: vec![],
        pattern: None,
        os_only: vec![],
        requires_param: req.map(str::to_owned),
        help_md: None,
    };

    // Valid acyclic chain: a -> b -> c
    let mut ok = base.clone();
    ok.params = vec![
        make_param("a", Some("b")),
        make_param("b", Some("c")),
        make_param("c", None),
    ];
    ok.validate().unwrap();

    // Direct 2-node cycle: a -> b -> a
    let mut cyc2 = base.clone();
    cyc2.params = vec![make_param("a", Some("b")), make_param("b", Some("a"))];
    let err = cyc2.validate().unwrap_err();
    assert!(err.to_string().contains("cyclic"), "unexpected err: {err}");
    assert_eq!(err.field(), Some("params[0].requires_param"));

    // 3-node lollipop cycle: a -> b -> c -> b
    let mut cyc3 = base;
    cyc3.params = vec![
        make_param("a", Some("b")),
        make_param("b", Some("c")),
        make_param("c", Some("b")),
    ];
    let err = cyc3.validate().unwrap_err();
    assert!(err.to_string().contains("cyclic"), "unexpected err: {err}");
}
