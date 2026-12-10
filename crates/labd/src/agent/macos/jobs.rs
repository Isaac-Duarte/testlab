//! macOS agent job execution: install (push `.pkg` + `0600` `/tmp/ControlUpEdgeDX.json`),
//! status query, and uninstall.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{AgentState, LabError, LabResult, Machine, Provider};

use super::{
    CONFIG_JSON_PATH, GUEST_DIR, INSTALL_LOG, MacOsStatus, cleanup_config_script, config_json,
    install_exit, prepare_script, run_script, secure_config_script, status_script,
    uninstall_script,
};
use crate::agent::jobs::{
    INSTALL_TIMEOUT, InstallExec, SCRIPT_TIMEOUT, Scrub, record_status, sh, status_unreadable,
};
use crate::agent::{
    TemplateValues, check_macos_template, clear_steps, display_command, linux, render, set_details,
    set_start_on_boot, tokenize,
};
use crate::jobs::JobCtx;
use crate::state::AppState;

/// A macOS guest's packages and `launchd` daemons (see [`status_script`]).
pub(in crate::agent) async fn query(
    provider: &Arc<dyn Provider>,
    m: &Machine,
    scrub: &Scrub,
) -> LabResult<MacOsStatus> {
    let out = sh(
        provider,
        &m.backend_ref,
        &status_script(),
        &[],
        SCRIPT_TIMEOUT,
    )
    .await?;
    MacOsStatus::parse(&out.stdout).ok_or_else(|| status_unreadable(m, &out, scrub))
}

/// Write the macOS registration JSON to a mode-`0600` temp file on `labd` so `push_file`
/// can copy it to `/tmp/ControlUpEdgeDX.json` without ever putting secrets in guest `ps`
/// arguments.
fn write_config_tempfile(json: &str) -> LabResult<tempfile::NamedTempFile> {
    let mut f = tempfile::Builder::new()
        .prefix("controlup-edgedx-")
        .suffix(".json")
        .tempfile()
        .map_err(|e| {
            LabError::Other(format!("create temp file for macOS agent config: {e}").into())
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).map_err(
            |e| LabError::Other(format!("chmod 0600 macOS agent config temp file: {e}").into()),
        )?;
    }
    f.write_all(json.as_bytes())
        .and_then(|()| f.flush())
        .map_err(|e| LabError::Other(format!("write macOS agent config temp file: {e}").into()))?;
    Ok(f)
}

/// macOS: copy the `.pkg` and `/tmp/ControlUpEdgeDX.json` (`0600`) in via `push_file` so
/// secrets never appear in guest process arguments, then run `sudo installer -pkg ...` with
/// `trap ... EXIT` deleting both files.
pub(in crate::agent) async fn run_install(
    exec: &InstallExec<'_>,
    i: &mut usize,
) -> LabResult<Option<&'static str>> {
    let InstallExec {
        ctx,
        provider,
        machine: m,
        profile,
        method,
        installer,
        local,
        code,
        scrub,
        opts: _,
    } = *exec;
    let template = tokenize(&method.command)?;
    check_macos_template(&m.os, &template).map_err(|e| {
        LabError::invalid(
            format!("Profile \"{}\": {e}", profile.name),
            Some("An admin can fix the command on the Agent profiles page (or reset it to the default)."),
        )
    })?;
    let prep = sh(
        provider,
        &m.backend_ref,
        &prepare_script(),
        &[],
        SCRIPT_TIMEOUT,
    )
    .await?;
    if prep.exit_code != 0 {
        return Err(LabError::backend(
            format!(
                "Couldn't create {GUEST_DIR} in the machine: {}",
                scrub.text(format!("{} {}", prep.stdout.trim(), prep.stderr.trim()).trim())
            ),
            Some("Check the machine has finished starting, then try again."),
        ));
    }
    let guest_installer = format!("{GUEST_DIR}/{}", installer.file_name);
    let bytes = provider
        .push_file(&m.backend_ref, local, &guest_installer)
        .await?;
    ctx.log(format!(
        "Copied {} ({:.1} MB) to {guest_installer}",
        installer.file_name,
        bytes as f64 / 1e6
    ))
    .await?;
    *i += 1;

    // Running the installer
    ctx.step(*i, None).await?;
    let cfg_json = config_json(&profile.tenant, code, profile.group.as_deref())?;
    let cfg_tmp = write_config_tempfile(&cfg_json)?;
    let pushed = provider
        .push_file(&m.backend_ref, cfg_tmp.path(), CONFIG_JSON_PATH)
        .await;
    drop(cfg_tmp);
    pushed?;

    let secure = sh(
        provider,
        &m.backend_ref,
        &secure_config_script(),
        &[],
        SCRIPT_TIMEOUT,
    )
    .await;
    let secured_ok = match secure {
        Ok(out) if out.exit_code == 0 => Ok(()),
        Ok(out) => Err(LabError::backend(
            format!(
                "Couldn't secure {CONFIG_JSON_PATH} in the machine: {}",
                scrub.text(format!("{} {}", out.stdout.trim(), out.stderr.trim()).trim())
            ),
            Some("Check the machine has finished starting, then try again."),
        )),
        Err(e) => Err(e),
    };
    if let Err(e) = secured_ok {
        let _ = sh(
            provider,
            &m.backend_ref,
            &cleanup_config_script(),
            &[],
            Duration::from_secs(30),
        )
        .await;
        return Err(e);
    }

    let rendered = render(
        &method.command,
        &TemplateValues {
            installer: &guest_installer,
            tenant: &profile.tenant,
            code,
            log: INSTALL_LOG,
        },
    );
    let (program, args) = match rendered {
        Ok(v) => v,
        Err(e) => {
            let _ = sh(
                provider,
                &m.backend_ref,
                &cleanup_config_script(),
                &[],
                Duration::from_secs(30),
            )
            .await;
            return Err(e);
        }
    };
    ctx.log(format!(
        "Running: {}",
        scrub.text(&display_command(&program, &args))
    ))
    .await?;
    let mut run = vec![guest_installer, program];
    run.extend(args);
    let out = sh(
        provider,
        &m.backend_ref,
        &run_script(),
        &run,
        INSTALL_TIMEOUT,
    )
    .await?;
    ctx.log(format!("The installer exited with code {}", out.exit_code))
        .await?;
    for (what, text) in [("output", &out.stdout), ("errors", &out.stderr)] {
        let t = linux::strip_ansi(text.trim());
        let t = t.trim();
        if !t.is_empty() {
            let t: String = scrub.text(t).chars().take(2000).collect();
            ctx.log(format!("Installer {what}: {t}")).await?;
        }
    }
    if let Err((msg, hint)) = install_exit(out.exit_code) {
        return Err(LabError::backend(msg, Some(hint)));
    }
    *i += 1;
    Ok(None)
}

/// Uninstall the ControlUp agent on a macOS guest and verify nothing remains.
pub(in crate::agent) async fn uninstall(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    scrub: &Scrub,
) -> LabResult<String> {
    ctx.step(0, None).await?;
    let ms = query(provider, m, scrub).await?;
    if !ms.installed() {
        let (_, msg) = record_status(st, m, &ms.to_status(), None, false).await?;
        ctx.log("The agent isn't installed: nothing to uninstall.")
            .await?;
        return Ok(msg);
    }
    let packages = ms.packages_to_forget();
    for p in &ms.packages {
        ctx.log(format!("Found the package {} {}", p.id, p.version))
            .await?;
    }
    for d in &ms.daemons {
        ctx.log(format!("Found the daemon {} ({})", d.label, d.status))
            .await?;
    }
    for path in &ms.paths {
        ctx.log(format!("Found {path}")).await?;
    }
    ctx.step(1, None).await?;
    if !packages.is_empty() {
        ctx.log(format!("Forgetting packages: {}", packages.join(" ")))
            .await?;
    }
    let out = sh(
        provider,
        &m.backend_ref,
        &uninstall_script(),
        &packages,
        INSTALL_TIMEOUT,
    )
    .await?;
    ctx.log(format!("The uninstall exited with code {}", out.exit_code))
        .await?;
    let tail = scrub.text(out.stdout.trim());
    if !tail.is_empty() {
        let t: String = tail
            .chars()
            .rev()
            .take(2000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        ctx.log(format!("Uninstall output: {t}")).await?;
    }
    if out.exit_code != 0 {
        let msg = format!(
            "The macOS uninstaller couldn't remove the agent (exit code {})",
            out.exit_code
        );
        set_details(
            &st.db,
            m.id,
            Some(&format!("Uninstall failed: {msg}")),
            None,
        )
        .await?;
        return Err(LabError::backend(
            msg,
            Some("Use Collect logs and read uninstall.log for the reason."),
        ));
    }
    ctx.step(2, None).await?;
    let ms = query(provider, m, scrub).await?;
    let (state, _) = record_status(st, m, &ms.to_status(), None, false).await?;
    if state != AgentState::NotInstalled {
        let mut left: Vec<String> = ms.packages.iter().map(|p| p.id.clone()).collect();
        left.extend(ms.daemons.iter().map(|d| d.label.clone()));
        left.extend(ms.paths.iter().cloned());
        return Err(LabError::backend(
            format!(
                "The uninstall finished, but this is still there: {}",
                left.join(", ")
            ),
            Some("Use Collect logs and read uninstall.log; restart the machine and try again."),
        ));
    }
    clear_steps(&st.db, m.id).await?;
    set_start_on_boot(&st.db, m.id, false).await?;
    Ok("The agent was uninstalled.".to_owned())
}
