use super::*;

fn words(s: &str) -> Vec<String> {
    crate::agent::tokenize(s).unwrap()
}

#[test]
fn config_json_formats_required_and_optional_group() {
    let without_group = config_json("acme.sip.controlup.com", "secret-code-123", None).unwrap();
    let v: serde_json::Value = serde_json::from_str(&without_group).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "Tenant": "acme.sip.controlup.com",
            "Device Registration Code": "secret-code-123"
        })
    );
    assert!(v.get("Device Group").is_none());

    let blank_group =
        config_json("acme.sip.controlup.com", "secret-code-123", Some("   ")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&blank_group).unwrap();
    assert!(v.get("Device Group").is_none());

    let with_group = config_json(
        "acme.sip.controlup.com",
        "secret-code-123",
        Some("Mac Lab Group"),
    )
    .unwrap();
    let v: serde_json::Value = serde_json::from_str(&with_group).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "Tenant": "acme.sip.controlup.com",
            "Device Registration Code": "secret-code-123",
            "Device Group": "Mac Lab Group"
        })
    );
}

#[test]
fn command_validation_accepts_installer_and_rejects_shell_ops() {
    for ok in [
        DEFAULT_COMMAND,
        r#"/usr/sbin/installer -pkg "{installer}" -target / -verboseR"#,
        r#"installer -target / -pkg "{installer}""#,
        r#"sudo /usr/local/bin/custom-install "{installer}""#,
    ] {
        assert_eq!(check_command(&words(ok)), Ok(()), "{ok}");
    }
    for (bad, why) in [
        ("sudo installer -target /", "-pkg"),
        (r#"sudo installer -pkg "{installer}""#, "-target"),
        ("sudo installer -pkg -target /", "-pkg needs"),
        (
            r#"sudo installer -pkg "{installer}" -target"#,
            "-target needs",
        ),
        (
            r#"sudo installer -pkg "{installer}" -target / && reboot"#,
            "without a shell",
        ),
        (
            r#"sudo installer -pkg "{installer}" -target /; rm -rf /"#,
            "without a shell",
        ),
        (
            r#"sudo installer -pkg "{installer}" -target / > {log}"#,
            "without a shell",
        ),
    ] {
        let err = check_command(&words(bad)).unwrap_err();
        assert!(err.contains(why), "{bad}: {err}");
    }
}

#[test]
fn run_script_traps_cleanup_for_config_and_pkg() {
    let sec = secure_config_script();
    assert!(sec.starts_with(SECURE_CONFIG_MARKER));
    assert!(
        sec.contains(&format!(
            "sudo chmod 0600 '{CONFIG_JSON_PATH}' 2>/dev/null || chmod 0600 '{CONFIG_JSON_PATH}'"
        )),
        "{sec}"
    );

    let s = run_script();
    assert!(s.starts_with(RUN_MARKER));
    assert!(s.contains("trap cleanup EXIT"));
    assert!(s.contains(CONFIG_JSON_PATH));
    assert!(s.contains("\"$pkg\""));
    assert!(s.contains(INSTALL_OUTPUT));
    let args = vec![
        "/var/tmp/testlab-agent/ControlUp-Agent-Manager.pkg".to_owned(),
        "sudo".to_owned(),
        "installer".to_owned(),
        "-pkg".to_owned(),
        "/var/tmp/testlab-agent/ControlUp-Agent-Manager.pkg".to_owned(),
        "-target".to_owned(),
        "/".to_owned(),
    ];
    let (pkg, prog, rest) = run_script_command(&args).unwrap();
    assert_eq!(pkg, "/var/tmp/testlab-agent/ControlUp-Agent-Manager.pkg");
    assert_eq!(prog, "sudo");
    assert_eq!(rest[0], "installer");
}

#[test]
fn status_parsing_and_conversion() {
    let out = "os\tmacOS 26.0\n\
        pkg\tcom.controlup.agentmanager\t2.18.1.411\n\
        pkg\tcom.controlup.edgedx.agent\t2.19.0.100\n\
        daemon\tcom.controlup.agentmanager\tRunning\t/Library/LaunchDaemons/com.controlup.agentmanager.plist\n\
        daemon\tcom.controlup.edgedx.agent\tRunning\t/Library/LaunchDaemons/com.controlup.edgedx.agent.plist\n\
        path\t/Library/Application Support/ControlUp\n\
        end\n";
    let ms = MacOsStatus::parse(out).unwrap();
    assert_eq!(ms.os.as_deref(), Some("macOS 26.0"));
    assert!(ms.installed());
    assert_eq!(
        ms.packages_to_forget(),
        vec!["com.controlup.agentmanager", "com.controlup.edgedx.agent"]
    );
    let st = ms.to_status();
    assert!(st.installed());
    assert!(st.running());
    assert_eq!(st.product.as_deref(), Some("ControlUp Edge DX Agent"));
    assert_eq!(st.version.as_deref(), Some("2.19.0.100"));
    assert_eq!(
        st.product_code.as_deref(),
        Some("com.controlup.edgedx.agent")
    );
    assert_eq!(
        st.service_line().as_deref(),
        Some(
            "ControlUp Agent Manager (com.controlup.agentmanager): Running; \
             ControlUp Edge DX Agent (com.controlup.edgedx.agent): Running"
        )
    );
    assert_eq!(
        st.agent_summary(),
        "The ControlUp Agent is installed and running."
    );

    let stopped = MacOsStatus::parse(&out.replace("Running", "Stopped")).unwrap();
    assert!(!stopped.to_status().running());

    let none = MacOsStatus::parse("os\tmacOS 26.0\nend\n").unwrap();
    assert!(!none.installed());
    assert!(!none.to_status().installed());
    assert!(MacOsStatus::parse("os\tmacOS 26.0\n").is_none());

    let bad = MacOsStatus::parse("pkg\tbad;rm -rf /\t1.0\nend\n").unwrap();
    assert!(bad.packages.is_empty());
    assert!(!bad.installed());
}

#[test]
fn stage_logs_script_is_bsd_safe_and_parses_paths_with_spaces() {
    let s = stage_logs_script(20 << 20, 200, 300 << 20);
    assert!(s.starts_with(STAGE_MARKER));
    assert!(s.contains(r"stat -f '%m\t%z\t%N'"), "{s}");
    assert!(!s.contains("-printf"), "BSD find has no -printf: {s}");
    let sample = "staged\t/Library/Application Support/ControlUp/agent.log\t/var/tmp/testlab-logs/0001.bin\t1024\t1024\t0\t\n\
        staged\t/var/tmp/testlab-agent/install-output.log\t/var/tmp/testlab-logs/0002.bin\t500\t500\t0\t\n\
        staged\t/Library/Logs/ControlUp/locked.log\t/var/tmp/testlab-logs/0003.bin\t10\t0\t0\tcouldn't read it\n\
        end\n";
    let staged = parse_staged(sample).unwrap();
    assert_eq!(staged.len(), 3);
    assert_eq!(
        staged[0].source,
        "/Library/Application Support/ControlUp/agent.log"
    );
    assert_eq!(staged[0].copied, 1024);
    assert!(staged[0].error.is_none());
    assert_eq!(staged[2].error.as_deref(), Some("couldn't read it"));
    assert!(parse_staged("staged\t/a\t/b\t1\t1\t0\t\n").is_none());
}

#[test]
fn install_exit_codes() {
    assert!(install_exit(0).is_ok());
    assert!(install_exit(1).unwrap_err().0.contains("exit code 1"));
    assert!(
        install_exit(127)
            .unwrap_err()
            .0
            .contains("isn't in the machine")
    );
    assert!(
        install_exit(137)
            .unwrap_err()
            .0
            .contains("stopped before it finished")
    );
}

#[test]
fn secrets_scrubbed_from_config_json_and_output() {
    let tenant = "acme-secret.sip.controlup.com";
    let code = "reg-secret-998877";
    let json = config_json(tenant, code, Some("Mac Group")).unwrap();
    let scrub = crate::agent::jobs::Scrub::new([tenant.to_owned(), code.to_owned()]);
    let scrubbed_json = scrub.text(&json);
    assert!(!scrubbed_json.contains(tenant), "{scrubbed_json}");
    assert!(!scrubbed_json.contains(code), "{scrubbed_json}");
    assert!(scrubbed_json.contains("<redacted>"), "{scrubbed_json}");
    assert!(scrubbed_json.contains("Mac Group"), "{scrubbed_json}");

    let noisy_out = format!(
        "installer: Package name is ControlUp Agent Manager\n\
         registering tenant={tenant} code={code}\n"
    );
    let scrubbed_out = scrub.text(&noisy_out);
    assert!(!scrubbed_out.contains(tenant), "{scrubbed_out}");
    assert!(!scrubbed_out.contains(code), "{scrubbed_out}");
}
