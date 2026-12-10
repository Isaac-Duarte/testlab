//! The agent jobs on a Windows, Linux or macOS machine: install (before-agent snapshot →
//! copy the installer in → run the silent-install command → check the service), uninstall,
//! check status. The OS specifics are in [`windows`], [`linux`] and [`macos`].
//!
//! Secrets: the registration code is opened only here, substituted into the command (or
//! macOS `0600` config JSON) right before it runs, and every line these jobs log or fail
//! with goes through [`Scrub`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    AgentMethod, AgentOsMethod, AgentState, InstallerFile, InstallerSource, LabError, LabResult,
    Machine, MachineState, OsFamily, Provider, User,
};

use super::linux::{self, LinuxStatus};
use super::macos;
use super::windows::{self, Status};
use super::{
    BEFORE_AGENT_DESCRIPTION, BEFORE_AGENT_SNAPSHOT, ProfileRecord, TemplateValues,
    display_command, installer, installer_dir, installer_path, method_for, os_label, render,
    set_details,
};
use crate::db;
use crate::images::golden::ps;
use crate::jobs::JobCtx;
use crate::secrets::{redact, redact_error};
use crate::services::machines::emit_machine;
use crate::state::AppState;

/// How long the silent install may run.
pub const INSTALL_TIMEOUT: Duration = Duration::from_mins(20);
/// How long to wait for the agent's service to report Running after msiexec finishes.
pub const SERVICE_WAIT: Duration = Duration::from_secs(90);
const SERVICE_POLL: Duration = Duration::from_secs(5);
pub(super) const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Known secret values, scrubbed from everything a job says.
#[derive(Clone, Default)]
pub struct Scrub(Vec<String>);

impl Scrub {
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        Self(values.into_iter().filter(|v| !v.is_empty()).collect())
    }
    fn refs(&self) -> Vec<&str> {
        self.0.iter().map(String::as_str).collect()
    }
    pub fn text(&self, s: &str) -> String {
        redact(s, &self.refs())
    }
    pub fn err(&self, e: LabError) -> LabError {
        redact_error(e, &self.refs())
    }
    pub fn values(&self) -> Vec<&str> {
        self.refs()
    }
}

/// Every secret labd knows that could turn up in an agent log: all profiles' tenants and
/// codes (a machine may have been installed with another profile) and the guest password.
pub async fn all_secrets(st: &AppState, machine: Option<uuid::Uuid>) -> Scrub {
    let mut v = Vec::new();
    if let Ok(profiles) = super::list_profiles(&st.db).await {
        for p in profiles {
            v.push(p.tenant.clone());
            if let Ok(c) = p.open_code(&st.secrets) {
                v.push(c);
            }
        }
    }
    if let Some(id) = machine
        && let Ok(Some(g)) = crate::images::store::get_guest(&st.db, &st.secrets, id).await
    {
        v.push(g.password);
    }
    Scrub::new(v)
}

/// How an install runs.
#[derive(Debug, Clone, Copy)]
pub struct InstallOpts {
    /// Take (or keep) the "before-agent" snapshot first.
    pub snapshot: bool,
    /// ONLYSTARTONBOOT=1: install without starting the agent; it registers on next boot.
    pub start_on_first_boot: bool,
}

/// Step labels of an install (shown from the start).
pub fn install_steps(snapshot: bool) -> Vec<String> {
    let mut s = Vec::new();
    if snapshot {
        s.push("Taking the before-agent snapshot".to_owned());
    }
    s.extend([
        "Copying the installer".to_owned(),
        "Running the installer".to_owned(),
        "Checking the agent service".to_owned(),
    ]);
    s
}

pub fn uninstall_steps() -> Vec<String> {
    vec![
        "Finding the installed agent".to_owned(),
        "Uninstalling the agent".to_owned(),
        "Checking it's gone".to_owned(),
    ]
}

pub fn check_steps() -> Vec<String> {
    vec!["Checking the agent".to_owned()]
}

/// Checks before queueing an agent job on `m` (plain-English errors).
pub fn check_can_run(m: &Machine) -> LabResult<()> {
    if !matches!(m.os, OsFamily::Windows | OsFamily::Linux | OsFamily::MacOs) {
        return Err(LabError::unsupported_with_hint(
            format!("Installing the agent automatically on {}", os_label(&m.os)),
            "Automatic installs support Windows, Linux and macOS. For other systems, set the profile's method to Guided and follow the steps on the Agent tab.",
        ));
    }
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("{} isn't running", m.name),
            Some(&format!(
                "Start it, wait until {} is up, and try again.",
                os_label(&m.os)
            )),
        ));
    }
    Ok(())
}

/// The installer an admin uploads for `os`, for hints.
fn installer_example(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "agentmanagersetup.msi",
        OsFamily::Linux => "sip-install-v2.sh",
        OsFamily::MacOs => "ControlUp Agent Manager.pkg",
    }
}

/// The profile's method for `m` must be automatic, with an installer uploaded.
pub fn check_profile(p: &ProfileRecord, m: &Machine) -> LabResult<()> {
    let method = method_for(&p.methods, &m.os);
    match method.method {
        AgentMethod::Automatic => {}
        AgentMethod::Guided => {
            return Err(LabError::invalid(
                format!(
                    "Profile \"{}\" installs the agent on {} with guided steps",
                    p.name,
                    os_label(&m.os)
                ),
                Some("Follow the steps on the machine's Agent tab and tick them off."),
            ));
        }
        AgentMethod::Off => {
            return Err(LabError::invalid(
                format!(
                    "Profile \"{}\" has no agent installer for {}",
                    p.name,
                    os_label(&m.os)
                ),
                Some("An admin can upload one and turn the method on, on the Agent profiles page."),
            ));
        }
    }
    if method.installer.is_none() && method.source != InstallerSource::Download {
        return Err(LabError::invalid(
            format!(
                "Profile \"{}\" has no {} installer uploaded yet",
                p.name,
                os_label(&m.os)
            ),
            Some(&format!(
                "An admin can upload it ({}) on the Agent profiles page.",
                installer_example(m.os)
            )),
        ));
    }
    Ok(())
}

pub(super) fn status_unreadable(
    m: &Machine,
    out: &lab_core::ExecOutput,
    scrub: &Scrub,
) -> LabError {
    let detail: String = scrub
        .text(format!("{} {}", out.stdout.trim(), out.stderr.trim()).trim())
        .chars()
        .take(300)
        .collect();
    LabError::backend(
        format!(
            "Couldn't read the agent's status from {} ({detail})",
            m.name
        ),
        Some(match m.os {
            OsFamily::Linux | OsFamily::MacOs => {
                "Check the machine is fully started (its guest agent answers), then use Check status."
            }
            OsFamily::Windows => {
                "Check the machine is fully started (signed-in desktop), then use Check status."
            }
        }),
    )
}

/// A Linux guest's packages and services (see [`linux::status_script`]).
async fn query_linux(
    provider: &Arc<dyn Provider>,
    m: &Machine,
    scrub: &Scrub,
) -> LabResult<LinuxStatus> {
    let out = sh(
        provider,
        &m.backend_ref,
        &linux::status_script(),
        &[],
        SCRIPT_TIMEOUT,
    )
    .await?;
    LinuxStatus::parse(&out.stdout).ok_or_else(|| status_unreadable(m, &out, scrub))
}

pub(crate) async fn query_status(
    provider: &Arc<dyn Provider>,
    m: &Machine,
    scrub: &Scrub,
) -> LabResult<Status> {
    match m.os {
        OsFamily::Linux => Ok(query_linux(provider, m, scrub).await?.to_status()),
        OsFamily::MacOs => Ok(macos::jobs::query(provider, m, scrub).await?.to_status()),
        OsFamily::Windows => {
            let out = ps(
                provider,
                &m.backend_ref,
                &windows::status_script(),
                SCRIPT_TIMEOUT,
            )
            .await?;
            Status::parse(&out.stdout).ok_or_else(|| status_unreadable(m, &out, scrub))
        }
    }
}

/// Store what a status says about the agent; returns the plain-words summary.
pub(super) async fn record_status(
    st: &AppState,
    m: &Machine,
    s: &Status,
    note: Option<&str>,
    expect_stopped: bool,
) -> LabResult<(AgentState, String)> {
    let product = format!(
        "{} {}",
        s.product.as_deref().unwrap_or("The agent"),
        s.version.as_deref().unwrap_or("")
    )
    .trim()
    .to_owned();
    let linux = m.os == OsFamily::Linux;
    let (state, mut msg) = match (s.installed(), s.running()) {
        // Linux has no Agent Manager: the service is the agent itself.
        // Intentionally concise: what's installed, then what happens next.
        (true, true) if linux => (
            AgentState::Installed,
            format!("{product} installed and running."),
        ),
        (true, true) => (
            AgentState::Installed,
            format!("{product} installed. {}", s.agent_summary()),
        ),
        (true, false) if expect_stopped && !s.services.is_empty() => (
            AgentState::Installed,
            format!("{product} installed. Starts and registers on the next restart."),
        ),
        (true, false) => (
            AgentState::Failed,
            match s.service_line() {
                Some(l) if matches!(m.os, OsFamily::Linux | OsFamily::MacOs) => format!(
                    "The agent is installed, but its service isn't running ({l}). Use Collect logs to see why."
                ),
                Some(l) => format!(
                    "The agent is installed, but its service isn't running ({l}). If it was installed to start on first boot, restart the machine; otherwise use Collect logs to see why."
                ),
                None => format!(
                    "The agent is installed, but {} has no ControlUp service. Use Collect logs to see why.",
                    os_label(&m.os)
                ),
            },
        ),
        (false, _) => (
            AgentState::NotInstalled,
            "The agent isn't installed.".to_owned(),
        ),
    };
    if let Some(n) = note {
        msg = format!("{msg} {n}");
    }
    let version = if s.installed() {
        Some(s.version.as_deref())
    } else {
        Some(None)
    };
    db::set_agent_state(&st.db, m.id, state, version).await?;
    set_details(&st.db, m.id, Some(&msg), Some(s.service_line().as_deref())).await?;
    emit_machine(st, m.id).await?;
    Ok((state, msg))
}

/// Take "before-agent" unless the machine already has one (then it's kept: it's from
/// before the earlier install, which is what you want to go back to).
pub async fn take_before_agent(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    by: &User,
) -> LabResult<()> {
    let existing = match provider.snapshots(&m.backend_ref).await {
        Ok(s) => s,
        Err(LabError::Unsupported { .. }) => {
            ctx.log(format!(
                "Skipping \"{BEFORE_AGENT_SNAPSHOT}\" snapshot (not supported while {} is running).",
                m.name
            ))
            .await?;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if existing.iter().any(|s| s.name == BEFORE_AGENT_SNAPSHOT) {
        ctx.log(format!(
            "Keeping the existing \"{BEFORE_AGENT_SNAPSHOT}\" snapshot (delete it on the Snapshots tab to take a new one)."
        ))
        .await?;
        return Ok(());
    }
    match provider
        .snapshot(
            &m.backend_ref,
            BEFORE_AGENT_SNAPSHOT,
            BEFORE_AGENT_DESCRIPTION,
        )
        .await
    {
        Ok(()) => {}
        Err(LabError::Unsupported { .. }) => {
            ctx.log(format!(
                "Skipping \"{BEFORE_AGENT_SNAPSHOT}\" snapshot (not supported while {} is running).",
                m.name
            ))
            .await?;
            return Ok(());
        }
        Err(e) => return Err(e),
    }
    db::record_snapshot(&st.db, m.id, BEFORE_AGENT_SNAPSHOT, &by.login).await?;
    db::audit(
        &st.db,
        Some(by),
        "snapshot.create",
        "machine",
        Some(m.id.to_string()),
        serde_json::json!({ "name": m.name, "snapshot": BEFORE_AGENT_SNAPSHOT, "automatic": true }),
    )
    .await?;
    ctx.log(format!(
        "Took \"{BEFORE_AGENT_SNAPSHOT}\": go back to it to test the install again."
    ))
    .await
}

/// Parameters for installing the ControlUp agent on a machine via [`install`].
pub struct InstallRequest<'a> {
    pub provider: &'a Arc<dyn Provider>,
    pub machine: &'a Machine,
    pub profile: &'a ProfileRecord,
    pub by: &'a User,
    pub step_base: usize,
    pub opts: InstallOpts,
}

pub(super) struct InstallExec<'a> {
    pub(super) ctx: &'a JobCtx,
    pub(super) provider: &'a Arc<dyn Provider>,
    pub(super) machine: &'a Machine,
    pub(super) profile: &'a ProfileRecord,
    pub(super) method: &'a AgentOsMethod,
    pub(super) installer: &'a InstallerFile,
    pub(super) local: &'a Path,
    pub(super) code: &'a str,
    pub(super) scrub: &'a Scrub,
    pub(super) opts: InstallOpts,
}

/// Install the agent from `req.profile` on `req.machine` (Windows, Linux or macOS). Steps
/// start at `req.step_base` (the create job runs this after its own steps). Returns the
/// outcome in plain words.
pub async fn install(st: &AppState, ctx: &JobCtx, req: InstallRequest<'_>) -> LabResult<String> {
    let m = req.machine;
    let profile = req.profile;
    check_profile(profile, m)?;
    let code = profile.open_code(&st.secrets)?;
    let scrub = Scrub::new([profile.tenant.clone(), code.clone()]);
    let result = install_inner(st, ctx, &req, &code, &scrub).await;
    match result {
        Ok(msg) => Ok(msg),
        Err(e) => {
            let e = scrub.err(e);
            let now = db::get_machine(&st.db, m.id).await?;
            if now.is_some_and(|n| n.agent_state == AgentState::Installing) {
                db::set_agent_state(&st.db, m.id, AgentState::Failed, None).await?;
            }
            let mut msg = format!("The install failed: {e}");
            if let Some(h) = e.hint() {
                msg = format!("{msg} {h}");
            }
            set_details(&st.db, m.id, Some(&msg), None).await?;
            emit_machine(st, m.id).await?;
            Err(e)
        }
    }
}

async fn install_inner(
    st: &AppState,
    ctx: &JobCtx,
    req: &InstallRequest<'_>,
    code: &str,
    scrub: &Scrub,
) -> LabResult<String> {
    let InstallRequest {
        provider,
        machine: m,
        profile,
        by,
        step_base,
        opts,
    } = *req;
    let mut method = method_for(&profile.methods, &m.os).clone();
    let mut i = step_base;
    if opts.snapshot {
        ctx.step(i, None).await?;
        take_before_agent(st, ctx, provider, m, by).await?;
        i += 1;
    }
    db::set_agent_profile(&st.db, m.id, Some(profile.id)).await?;
    db::set_agent_state(&st.db, m.id, AgentState::Installing, None).await?;
    set_details(
        &st.db,
        m.id,
        Some(&format!("Installing with profile \"{}\"…", profile.name)),
        None,
    )
    .await?;
    emit_machine(st, m.id).await?;

    // Copying the installer (downloading the latest first, if that's the source)
    ctx.step(i, None).await?;
    if installer::needs_download(
        &method,
        &installer_dir(&st.config.data_dir, profile.id, &m.os),
    ) {
        ctx.log(format!(
            "Downloading the latest installer from {}",
            method.download_url
        ))
        .await?;
        match installer::download(
            &st.db,
            &st.config.data_dir,
            profile.id,
            &m.os,
            &method.download_url,
            installer::DOWNLOADED_BY,
            st.config.allow_private_downloads_enabled(),
        )
        .await
        {
            Ok((_, file)) => {
                ctx.log(format!(
                    "Downloaded {} ({:.1} MB, SHA-256 {})",
                    file.file_name,
                    file.size_bytes as f64 / 1e6,
                    file.sha256
                ))
                .await?;
                method.installer = Some(file);
            }
            Err(e) if method.installer.is_some() => {
                ctx.log(format!(
                    "Couldn't download a newer installer ({e}); using the copy from {}",
                    method
                        .installer
                        .as_ref()
                        .map(|f| db::fmt_ts(f.uploaded_at))
                        .unwrap_or_default()
                ))
                .await?;
            }
            Err(e) => return Err(e),
        }
    }
    let installer = method.installer.clone().ok_or_else(|| {
        LabError::invalid(
            format!(
                "Profile \"{}\" has no {} installer yet",
                profile.name,
                os_label(&m.os)
            ),
            Some("An admin can upload one, or download the latest, on the Agent profiles page."),
        )
    })?;
    let local = installer_path(&st.config.data_dir, profile.id, &m.os, &installer.file_name);
    if !local.is_file() {
        return Err(LabError::invalid(
            format!(
                "The installer {} of profile \"{}\" is missing on the Testlab host",
                installer.file_name, profile.name
            ),
            Some("Upload it again (or download the latest) on the Agent profiles page."),
        ));
    }
    let exec = InstallExec {
        ctx,
        provider,
        machine: m,
        profile,
        method: &method,
        installer: &installer,
        local: &local,
        code,
        scrub,
        opts,
    };
    let note = match m.os {
        OsFamily::Linux => run_linux(&exec, &mut i).await?,
        OsFamily::MacOs => macos::jobs::run_install(&exec, &mut i).await?,
        OsFamily::Windows => run_windows(&exec, &mut i).await?,
    };

    // Checking the agent service
    ctx.step(i, None).await?;
    let started = tokio::time::Instant::now();
    let status = loop {
        let s = query_status(provider, m, scrub).await?;
        if (s.installed() && s.running()) || started.elapsed() >= SERVICE_WAIT {
            break s;
        }
        // Not meant to start until the next boot: once the service exists, that's it.
        if opts.start_on_first_boot && s.installed() && !s.services.is_empty() {
            break s;
        }
        if !s.installed() && started.elapsed() >= SERVICE_POLL * 2 {
            break s;
        }
        tokio::time::sleep(SERVICE_POLL).await;
    };
    if let Some(l) = status.service_line() {
        ctx.log(format!("Service: {l}")).await?;
    }
    // ONLYSTARTONBOOT=1 goes into the agent's settings; the Agent Manager 2.18 MSI still
    // starts its service, which then waits for the next boot to register.
    let boot_note = (opts.start_on_first_boot && status.running())
        .then_some("Registers on the next restart (Start on first boot).");
    let note = match (note, boot_note) {
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (a, b) => a.or(b).map(str::to_owned),
    };
    let (state, msg) =
        record_status(st, m, &status, note.as_deref(), opts.start_on_first_boot).await?;
    crate::agent::set_start_on_boot(
        &st.db,
        m.id,
        opts.start_on_first_boot && state == AgentState::Installed,
    )
    .await?;
    match state {
        AgentState::Installed => Ok(msg),
        AgentState::NotInstalled if matches!(m.os, OsFamily::Linux | OsFamily::MacOs) => {
            Err(LabError::backend(
                "The installer finished, but the machine has no ControlUp agent or service",
                Some("Use Collect logs and read install-output.log for the reason."),
            ))
        }
        AgentState::NotInstalled => Err(LabError::backend(
            "The installer finished, but Windows doesn't list the agent as installed",
            Some("Use Collect logs and read install.log for the reason."),
        )),
        _ => Err(LabError::backend(
            msg,
            Some(
                "Collect logs from the Agent tab; go back to the before-agent snapshot to try again.",
            ),
        )),
    }
}

/// Windows: copy the MSI in and run the command (msiexec from PowerShell with an exact
/// command line). Returns a note about the outcome (e.g. a restart is needed).
async fn run_windows(exec: &InstallExec<'_>, i: &mut usize) -> LabResult<Option<&'static str>> {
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
        opts,
    } = *exec;
    let prep = ps(
        provider,
        &m.backend_ref,
        &windows::prepare_script(),
        SCRIPT_TIMEOUT,
    )
    .await?;
    if prep.exit_code != 0 {
        return Err(LabError::backend(
            format!(
                "Couldn't create {} in the machine: {}",
                windows::GUEST_DIR,
                scrub.text(prep.stderr.trim())
            ),
            Some("Check the machine has finished starting, then try again."),
        ));
    }
    let guest_installer = format!("{}\\{}", windows::GUEST_DIR, installer.file_name);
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
    let (program, mut args) = render(
        &method.command,
        &TemplateValues {
            installer: &guest_installer,
            tenant: &profile.tenant,
            code,
            log: windows::INSTALL_LOG,
        },
    )?;
    args.extend(windows::msi_extras(
        &args,
        profile.group.as_deref(),
        profile.proxy.as_deref(),
        opts.start_on_first_boot,
    ));
    let program = windows::resolve_program(&program);
    let out = if program == windows::MSIEXEC {
        // Profiles saved before this check existed: fail now, not after the timeout.
        if let Err(why) = windows::check_msiexec_args(&args) {
            return Err(LabError::invalid(
                format!(
                    "Profile \"{}\"'s Windows install command won't work with msiexec: {why}",
                    profile.name
                ),
                Some(
                    "msiexec would show its help dialog and wait. An admin can fix the command on the Agent profiles page (or reset it to the default).",
                ),
            ));
        }
        // A log lets the run notice msiexec stuck on its help dialog (and Collect logs
        // needs one anyway).
        if windows::msiexec_log(&args).is_none() {
            args.extend(["/l*v".to_owned(), windows::INSTALL_LOG.to_owned()]);
        }
        let log = windows::msiexec_log(&args).map(str::to_owned);
        // msiexec parses its own command line (PROP="a b"), which guest-exec's per-argument
        // quoting can't produce: start it from PowerShell with the exact line instead.
        let line = windows::msi_command_line(&args);
        ctx.log(format!("Running: {program} {}", scrub.text(&line)))
            .await?;
        ps(
            provider,
            &m.backend_ref,
            &windows::run_script(&program, &line, log.as_deref()),
            INSTALL_TIMEOUT,
        )
        .await?
    } else {
        ctx.log(format!(
            "Running: {}",
            scrub.text(&display_command(&program, &args))
        ))
        .await?;
        provider
            .exec(&m.backend_ref, &program, &args, Some(INSTALL_TIMEOUT))
            .await?
    };
    ctx.log(format!("The installer exited with code {}", out.exit_code))
        .await?;
    for (what, text) in [("output", &out.stdout), ("errors", &out.stderr)] {
        let t = text.trim();
        if !t.is_empty() && !windows::is_progress_noise(t) {
            let t: String = scrub.text(t).chars().take(2000).collect();
            ctx.log(format!("Installer {what}: {t}")).await?;
        }
    }
    let note = match windows::msi_exit(out.exit_code) {
        Ok(n) => n,
        Err((msg, hint)) => return Err(LabError::backend(msg, Some(hint))),
    };
    *i += 1;
    Ok(note)
}

/// Linux: copy the installer in and run the command through `/bin/sh` (no shell parsing of
/// the command itself: every word is one argument). The install script gets the profile's
/// group and proxy as `-g`, `-p`, and `-x`.
async fn run_linux(exec: &InstallExec<'_>, i: &mut usize) -> LabResult<Option<&'static str>> {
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
    // Profiles saved before the check existed: fail now with the reason.
    let template = super::tokenize(&method.command)?;
    super::check_linux_template(&m.os, &template).map_err(|e| {
        LabError::invalid(
            format!("Profile \"{}\": {e}", profile.name),
            Some("An admin can fix the command on the Agent profiles page (or reset it to the default)."),
        )
    })?;
    let prep = sh(
        provider,
        &m.backend_ref,
        &linux::prepare_script(),
        &[],
        SCRIPT_TIMEOUT,
    )
    .await?;
    if prep.exit_code != 0 {
        return Err(LabError::backend(
            format!(
                "Couldn't create {} in the machine: {}",
                linux::GUEST_DIR,
                scrub.text(format!("{} {}", prep.stdout.trim(), prep.stderr.trim()).trim())
            ),
            Some("Check the machine has finished starting, then try again."),
        ));
    }
    let guest_installer = format!("{}/{}", linux::GUEST_DIR, installer.file_name);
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
    let (program, mut args) = render(
        &method.command,
        &TemplateValues {
            installer: &guest_installer,
            tenant: &profile.tenant,
            code,
            log: linux::INSTALL_LOG,
        },
    )?;
    let script = linux::runs_script(&template).is_some();
    if script {
        let extras = linux::script_extras(
            &args,
            profile.group.as_deref(),
            profile.proxy.as_deref(),
            profile.proxy_test_ip.as_deref(),
        );
        args.extend(extras);
    }
    ctx.log(format!(
        "Running: {}",
        scrub.text(&display_command(&program, &args))
    ))
    .await?;
    let mut run = vec![guest_installer.clone(), program];
    run.extend(args);
    let out = sh(
        provider,
        &m.backend_ref,
        &linux::run_script(),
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
    if let Err((msg, hint)) = linux::install_exit(out.exit_code, script) {
        return Err(LabError::backend(msg, Some(hint)));
    }
    *i += 1;
    Ok(None)
}

/// Run a shell script in a Linux or macOS guest (`/bin/sh -c`), `args` as `$1...`.
pub(crate) async fn sh(
    provider: &Arc<dyn Provider>,
    vm: &str,
    script: &str,
    args: &[String],
    timeout: Duration,
) -> LabResult<lab_core::ExecOutput> {
    provider
        .exec(vm, linux::SH, &linux::sh_args(script, args), Some(timeout))
        .await
}

/// Uninstall the agent (Windows: msiexec /x with the installed products' codes; Linux: the
/// package manager, and the install script's files and service; macOS: `launchctl bootout`,
/// ControlUp files/plists and `pkgutil --forget`).
pub async fn uninstall(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
) -> LabResult<String> {
    let scrub = all_secrets(st, Some(m.id)).await;
    if m.os == OsFamily::Linux {
        return uninstall_linux(st, ctx, provider, m, &scrub)
            .await
            .map_err(|e| scrub.err(e));
    }
    if m.os == OsFamily::MacOs {
        return macos::jobs::uninstall(st, ctx, provider, m, &scrub)
            .await
            .map_err(|e| scrub.err(e));
    }
    let r = async {
        ctx.step(0, None).await?;
        let s = query_status(provider, m, &scrub).await?;
        let products = s.uninstall_order();
        if products.is_empty() {
            let (_, msg) = record_status(st, m, &s, None, false).await?;
            ctx.log("The agent isn't installed: nothing to uninstall.")
                .await?;
            return Ok(msg);
        }
        for (name, code) in &products {
            ctx.log(format!("Found {name} ({code})")).await?;
        }
        ctx.step(1, None).await?;
        ps(
            provider,
            &m.backend_ref,
            &windows::prepare_script(),
            SCRIPT_TIMEOUT,
        )
        .await?;
        // The Agent Manager first: while it runs, it reinstalls the agent it manages.
        // One log for all of them (`/l*v+` appends).
        let mut note = None;
        for (name, code) in &products {
            let args: Vec<String> = [
                "/x",
                code.as_str(),
                "/qn",
                "/norestart",
                "/l*v+",
                windows::UNINSTALL_LOG,
            ]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
            ctx.log(format!(
                "Removing {name}: {}",
                display_command(windows::MSIEXEC, &args)
            ))
            .await?;
            let out = provider
                .exec(
                    &m.backend_ref,
                    windows::MSIEXEC,
                    &args,
                    Some(INSTALL_TIMEOUT),
                )
                .await?;
            ctx.log(format!("msiexec exited with code {}", out.exit_code))
                .await?;
            // 1605: not installed (any more), e.g. removed along with the Manager.
            if out.exit_code == 1605 {
                continue;
            }
            match windows::msi_exit(out.exit_code) {
                Ok(n) => note = note.or(n),
                Err((msg, hint)) => {
                    let msg = msg.replace("installer", "uninstaller");
                    let msg = format!("{name}: {msg}");
                    set_details(
                        &st.db,
                        m.id,
                        Some(&format!("Uninstall failed: {msg}")),
                        None,
                    )
                    .await?;
                    return Err(LabError::backend(
                        msg,
                        Some(if hint.contains("install.log") {
                            "Use Collect logs and read uninstall.log for the reason."
                        } else {
                            hint
                        }),
                    ));
                }
            }
        }
        ctx.step(2, None).await?;
        let s = query_status(provider, m, &scrub).await?;
        let (state, _msg) = record_status(st, m, &s, note, false).await?;
        if state != AgentState::NotInstalled {
            let left = s
                .uninstall_order()
                .into_iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
                .join(", ");
            let left = if left.is_empty() {
                "the agent".to_owned()
            } else {
                left
            };
            return Err(LabError::backend(
                format!("msiexec finished, but this is still installed: {left}"),
                Some("Use Collect logs and read uninstall.log; restart the machine and try again."),
            ));
        }
        crate::agent::clear_steps(&st.db, m.id).await?;
        crate::agent::set_start_on_boot(&st.db, m.id, false).await?;
        Ok("The agent was uninstalled.".to_owned())
    }
    .await;
    r.map_err(|e| scrub.err(e))
}

async fn uninstall_linux(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    scrub: &Scrub,
) -> LabResult<String> {
    ctx.step(0, None).await?;
    let ls = query_linux(provider, m, scrub).await?;
    if !ls.installed() {
        let (_, msg) = record_status(st, m, &ls.to_status(), None, false).await?;
        ctx.log("The agent isn't installed: nothing to uninstall.")
            .await?;
        return Ok(msg);
    }
    let packages = ls.packages_to_remove();
    for p in &ls.packages {
        ctx.log(format!("Found the package {} {}", p.name, p.version))
            .await?;
    }
    if ls.script_install() {
        ctx.log(format!(
            "Found the agent installed by the install script ({}, {})",
            linux::SCRIPT_DIR,
            linux::SCRIPT_UNIT
        ))
        .await?;
    }
    for u in &ls.units {
        ctx.log(format!("Found the service {} ({})", u.id, u.description))
            .await?;
    }
    if packages.is_empty() && !ls.script_install() {
        return Err(LabError::backend(
            "The agent's service is there, but no package or install-script files to remove",
            Some(
                "It was installed some other way. Go back to the before-agent snapshot, or remove it inside the machine.",
            ),
        ));
    }
    ctx.step(1, None).await?;
    if !packages.is_empty() {
        ctx.log(format!("Removing: {}", packages.join(" "))).await?;
    }
    let out = sh(
        provider,
        &m.backend_ref,
        &linux::uninstall_script(),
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
            "The package manager couldn't remove the agent (exit code {})",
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
    let ls = query_linux(provider, m, scrub).await?;
    let (state, _) = record_status(st, m, &ls.to_status(), None, false).await?;
    if state != AgentState::NotInstalled {
        let mut left: Vec<String> = ls.packages.iter().map(|p| p.name.clone()).collect();
        left.extend(ls.units.iter().map(|u| u.id.clone()));
        if ls.script_agent {
            left.push(linux::SCRIPT_AGENT.to_owned());
        }
        return Err(LabError::backend(
            format!(
                "The uninstall finished, but this is still there: {}",
                left.join(", ")
            ),
            Some("Use Collect logs and read uninstall.log; restart the machine and try again."),
        ));
    }
    crate::agent::clear_steps(&st.db, m.id).await?;
    crate::agent::set_start_on_boot(&st.db, m.id, false).await?;
    Ok("The agent was uninstalled.".to_owned())
}

/// "Check status": read the agent's state from the machine and record it.
pub async fn check(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    m: &Machine,
) -> LabResult<String> {
    let scrub = all_secrets(st, Some(m.id)).await;
    let r = async {
        ctx.step(0, None).await?;
        let s = query_status(provider, m, &scrub).await?;
        if let Some(l) = s.service_line() {
            ctx.log(format!("Service: {l}")).await?;
        }
        let mut on_boot = crate::agent::start_on_boot(&st.db, m.id).await?;
        // The ControlUp Agent itself running means it registered: the first boot happened.
        if on_boot
            && s.agent_services()
                .iter()
                .any(|a| a.status.eq_ignore_ascii_case("running"))
        {
            on_boot = false;
        }
        let note = (on_boot && s.running())
            .then_some("Registers on the next restart (Start on first boot).");
        let (state, msg) = record_status(st, m, &s, note, on_boot).await?;
        crate::agent::set_start_on_boot(&st.db, m.id, on_boot && state == AgentState::Installed)
            .await?;
        ctx.log(msg.clone()).await?;
        Ok(msg)
    }
    .await;
    r.map_err(|e| scrub.err(e))
}
