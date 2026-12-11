//! ControlUp agent domain services: profile management, installer upload/download,
//! per-machine agent jobs, log collection downloads, and guided-install checklists.

use std::sync::Arc;

use axum::body::Body;
use futures_util::StreamExt;
use lab_core::{
    AgentMethod, AgentOsMethodInput, AgentProfile, AgentState, CreateAgentProfileRequest,
    GuidedCompleteRequest, GuidedStepRequest, InstallAgentRequest, InstallerFile, Job, JobKind,
    LabError, LabResult, Machine, MachineAgent, OsFamily, RevealCodeResponse,
    UpdateAgentProfileRequest,
};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::agent::{self, ProfileRecord, jobs, logs};
use crate::auth::CurrentUser;
use crate::db;
use crate::error::internal;
use crate::services::machines::{
    AuditedJobSpec, audit as audit_machine, audited_job, emit_machine, load_usable, load_visible,
    node_for_machine,
};
use crate::state::AppState;

pub use crate::agent::installer::MAX_INSTALLER_BYTES;

async fn audit_profile(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    p: &ProfileRecord,
    detail: serde_json::Value,
) -> LabResult<()> {
    let mut detail = detail;
    if let Some(o) = detail.as_object_mut() {
        o.insert("name".into(), p.name.clone().into());
    }
    db::audit(
        &st.db,
        Some(&user.0),
        action,
        "agent_profile",
        Some(p.id.to_string()),
        detail,
    )
    .await
}

async fn view(st: &AppState, user: &CurrentUser, p: &ProfileRecord) -> LabResult<AgentProfile> {
    let usage = agent::profile_usage(&st.db).await?;
    Ok(p.to_api(
        user.is_admin(),
        usage.get(&p.id.to_string()).copied().unwrap_or(0),
    ))
}

/// Audit summary for per-OS method changes (never includes tenant or registration code).
fn method_audit(input: Option<&AgentOsMethodInput>) -> serde_json::Value {
    match input {
        None => serde_json::Value::Null,
        Some(i) => serde_json::json!({
            "method": i.method,
            "source": i.source,
            "download_url": i.download_url,
            "command": i.command,
            "steps": i.steps.as_ref().map(Vec::len),
        }),
    }
}

// ---------- profiles ----------

pub async fn list_profiles(st: &AppState, user: &CurrentUser) -> LabResult<Vec<AgentProfile>> {
    let usage = agent::profile_usage(&st.db).await?;
    Ok(agent::list_profiles(&st.db)
        .await?
        .iter()
        .map(|p| {
            p.to_api(
                user.is_admin(),
                usage.get(&p.id.to_string()).copied().unwrap_or(0),
            )
        })
        .collect())
}

pub async fn get_profile(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<AgentProfile> {
    let p = agent::require_profile(&st.db, id).await?;
    view(st, user, &p).await
}

pub async fn create_profile(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateAgentProfileRequest,
) -> LabResult<AgentProfile> {
    user.require_admin()?;
    let name = agent::validate_profile_name(&req.name).map_err(|e| e.on_field("name"))?;
    let tenant = agent::validate_tenant(&req.tenant).map_err(|e| e.on_field("tenant"))?;
    let code = agent::validate_credential("registration code", &req.code)
        .map_err(|e| e.on_field("code"))?;
    let group = agent::validate_group(req.group.as_deref())
        .map_err(|e| e.on_field("group"))?
        .flatten();
    let proxy = agent::validate_proxy(req.proxy.as_deref())
        .map_err(|e| e.on_field("proxy"))?
        .flatten();
    let proxy_test_ip = agent::validate_proxy_test_ip(req.proxy_test_ip.as_deref())
        .map_err(|e| e.on_field("proxy_test_ip"))?
        .flatten();
    agent::check_proxy_pair(proxy.as_deref(), proxy_test_ip.as_deref())
        .map_err(|e| e.on_field("proxy_test_ip"))?;
    let mut methods = agent::default_methods();
    for (os, input) in [
        (OsFamily::Windows, &req.windows),
        (OsFamily::Linux, &req.linux),
        (OsFamily::MacOs, &req.mac_os),
    ] {
        if let Some(i) = input {
            let m = agent::apply_input_with_policy(
                agent::method_for(&methods, &os),
                os,
                i,
                st.config.allow_private_downloads_enabled(),
            )?;
            *agent::method_for_mut(&mut methods, &os) = m;
        }
    }
    let id = Uuid::new_v4();
    let now = db::now();
    let p = ProfileRecord {
        id,
        name,
        tenant,
        code_sealed: st.secrets.seal(&agent::code_purpose(id), &code)?,
        group,
        proxy,
        proxy_test_ip,
        methods,
        created_at: now,
        updated_at: now,
        updated_by: Some(user.0.login.clone()),
    };
    agent::insert_profile(&st.db, &p).await?;
    audit_profile(
        st,
        user,
        "agent_profile.create",
        &p,
        serde_json::json!({
            "group": p.group,
            "proxy": p.proxy,
            "proxy_test_ip": p.proxy_test_ip,
            "windows": method_audit(req.windows.as_ref()),
            "linux": method_audit(req.linux.as_ref()),
            "mac_os": method_audit(req.mac_os.as_ref()),
        }),
    )
    .await?;
    view(st, user, &p).await
}

pub async fn update_profile(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UpdateAgentProfileRequest,
) -> LabResult<AgentProfile> {
    user.require_admin()?;
    let mut p = agent::require_profile(&st.db, id).await?;
    if let Some(n) = &req.name {
        p.name = agent::validate_profile_name(n).map_err(|e| e.on_field("name"))?;
    }
    if let Some(t) = &req.tenant {
        p.tenant = agent::validate_tenant(t).map_err(|e| e.on_field("tenant"))?;
    }
    if let Some(g) = agent::validate_group(req.group.as_deref()).map_err(|e| e.on_field("group"))? {
        p.group = g;
    }
    if let Some(x) = agent::validate_proxy(req.proxy.as_deref()).map_err(|e| e.on_field("proxy"))? {
        p.proxy = x;
    }
    if let Some(x) = agent::validate_proxy_test_ip(req.proxy_test_ip.as_deref())
        .map_err(|e| e.on_field("proxy_test_ip"))?
    {
        p.proxy_test_ip = x;
    }
    agent::check_proxy_pair(p.proxy.as_deref(), p.proxy_test_ip.as_deref())
        .map_err(|e| e.on_field("proxy_test_ip"))?;
    if let Some(c) = &req.code {
        let code =
            agent::validate_credential("registration code", c).map_err(|e| e.on_field("code"))?;
        p.code_sealed = st.secrets.seal(&agent::code_purpose(id), &code)?;
    }
    for (os, input) in [
        (OsFamily::Windows, &req.windows),
        (OsFamily::Linux, &req.linux),
        (OsFamily::MacOs, &req.mac_os),
    ] {
        if let Some(i) = input {
            let m = agent::apply_input_with_policy(
                agent::method_for(&p.methods, &os),
                os,
                i,
                st.config.allow_private_downloads_enabled(),
            )?;
            *agent::method_for_mut(&mut p.methods, &os) = m;
        }
    }
    p.updated_at = db::now();
    p.updated_by = Some(user.0.login.clone());
    agent::update_profile(&st.db, &p).await?;
    audit_profile(
        st,
        user,
        "agent_profile.update",
        &p,
        serde_json::json!({
            "renamed": req.name.is_some(),
            "tenant_changed": req.tenant.is_some(),
            "code_changed": req.code.is_some(),
            "group": req.group,
            "proxy": req.proxy,
            "proxy_test_ip": req.proxy_test_ip,
            "windows": method_audit(req.windows.as_ref()),
            "linux": method_audit(req.linux.as_ref()),
            "mac_os": method_audit(req.mac_os.as_ref()),
        }),
    )
    .await?;
    view(st, user, &p).await
}

pub async fn delete_profile(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<()> {
    user.require_admin()?;
    let p = agent::require_profile(&st.db, id).await?;
    let installing = db::list_machines(&st.db)
        .await?
        .into_iter()
        .any(|m| m.agent_profile_id == Some(id) && m.agent_state == AgentState::Installing);
    if installing {
        return Err(LabError::conflict(
            format!(
                "Profile \"{}\" is being used by an install right now",
                p.name
            ),
            Some("Wait for it to finish, then delete the profile."),
        ));
    }
    agent::delete_profile(&st.db, id).await?;
    let dir = agent::agent_dir(&st.config.data_dir)
        .join("profiles")
        .join(id.to_string());
    if let Err(e) = tokio::fs::remove_dir_all(&dir).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %dir.display(), "couldn't delete a deleted profile's installers: {e}");
    }
    audit_profile(st, user, "agent_profile.delete", &p, serde_json::json!({})).await
}

pub async fn reveal_code(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<RevealCodeResponse> {
    if !user.is_admin() {
        return Err(LabError::forbidden(
            "Only admins can see a registration code",
            Some("Installs don't need it. Ask an admin if you do."),
        ));
    }
    let p = agent::require_profile(&st.db, id).await?;
    let code = p.open_code(&st.secrets)?;
    audit_profile(
        st,
        user,
        "agent_profile.reveal_code",
        &p,
        serde_json::json!({}),
    )
    .await?;
    Ok(RevealCodeResponse { code })
}

pub async fn upload_installer(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    os_raw: &str,
    file_name_raw: &str,
    body: Body,
) -> LabResult<AgentProfile> {
    user.require_admin()?;
    let os = agent::parse_os(os_raw)?;
    let file_name = agent::validate_file_name(file_name_raw)?;
    let _p = agent::require_profile(&st.db, id).await?;
    let dir = agent::installer_dir(&st.config.data_dir, id, &os);
    tokio::fs::create_dir_all(&dir).await.map_err(internal)?;
    let part = dir.join(format!(".upload-{}", Uuid::new_v4()));
    let res = async {
        let mut f = tokio::fs::File::create(&part).await.map_err(internal)?;
        let mut hash = Sha256::new();
        let mut size: u64 = 0;
        let mut head: Vec<u8> = Vec::with_capacity(64);
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                LabError::invalid(
                    format!("The upload was interrupted: {e}"),
                    Some("Try again."),
                )
            })?;
            size += chunk.len() as u64;
            if size > MAX_INSTALLER_BYTES {
                return Err(LabError::invalid(
                    "That installer is over 2 GiB",
                    Some("Upload the agent's installer (.msi / .deb), not a whole media bundle."),
                ));
            }
            if head.len() < 64 {
                let take = (64 - head.len()).min(chunk.len());
                head.extend_from_slice(&chunk[..take]);
            }
            hash.update(&chunk);
            f.write_all(&chunk).await.map_err(internal)?;
        }
        f.sync_all().await.map_err(internal)?;
        if size == 0 {
            return Err(LabError::invalid(
                "The uploaded file is empty",
                Some("Pick the installer file again."),
            ));
        }
        agent::installer::check_kind(&os, &file_name, &head)?;
        Ok((size, hex::encode(hash.finalize())))
    }
    .await;
    let (size, sha256) = match res {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e);
        }
    };
    let (mut p2, _) = agent::installer::store(
        &st.db,
        &dir,
        id,
        &os,
        &part,
        InstallerFile {
            file_name: file_name.clone(),
            size_bytes: size,
            sha256: sha256.clone(),
            uploaded_at: db::now(),
            uploaded_by: user.0.login.clone(),
            source_url: None,
        },
    )
    .await?;
    p2.updated_at = db::now();
    p2.updated_by = Some(user.0.login.clone());
    agent::update_profile(&st.db, &p2).await?;
    audit_profile(
        st,
        user,
        "agent_profile.upload_installer",
        &p2,
        serde_json::json!({ "os": agent::os_key(&os), "file_name": file_name, "size_bytes": size, "sha256": sha256 }),
    )
    .await?;
    view(st, user, &p2).await
}

pub async fn download_installer(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    os_raw: &str,
) -> LabResult<AgentProfile> {
    user.require_admin()?;
    let os = agent::parse_os(os_raw)?;
    let p = agent::require_profile(&st.db, id).await?;
    let mut url = agent::method_for(&p.methods, &os).download_url.clone();
    if url.trim().is_empty() {
        url = agent::default_method(&os).download_url;
    }
    if url.trim().is_empty() {
        return Err(LabError::invalid(
            format!("There's nothing to download for {}", agent::os_label(&os)),
            Some("Upload the installer instead."),
        ));
    }
    let (mut p2, file) = agent::installer::download(
        &st.db,
        &st.config.data_dir,
        id,
        &os,
        &url,
        &user.0.login,
        st.config.allow_private_downloads_enabled(),
    )
    .await?;
    agent::method_for_mut(&mut p2.methods, &os)
        .download_url
        .clone_from(&url);
    p2.updated_at = db::now();
    p2.updated_by = Some(user.0.login.clone());
    agent::update_profile(&st.db, &p2).await?;
    audit_profile(
        st,
        user,
        "agent_profile.download_installer",
        &p2,
        serde_json::json!({ "os": agent::os_key(&os), "url": url, "file_name": file.file_name,
            "size_bytes": file.size_bytes, "sha256": file.sha256 }),
    )
    .await?;
    view(st, user, &p2).await
}

// ---------- machine agent operations ----------

pub async fn machine_agent(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<MachineAgent> {
    let m = load_visible(st, user, id).await?;
    agent::machine_agent(&st.db, &m).await
}

pub async fn install_agent(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &InstallAgentRequest,
) -> LabResult<Job> {
    let m = load_usable(st, user, id).await?;
    let p = agent::require_profile(&st.db, req.profile_id).await?;
    jobs::check_profile(&p, &m)?;
    jobs::check_can_run(&m)?;
    st.jobs.ensure_idle(id)?;
    let provider = node_for_machine(st, &m).await?.provider();
    let start_on_first_boot = req.start_on_first_boot.unwrap_or(false);
    if start_on_first_boot && m.os != OsFamily::Windows {
        return Err(LabError::invalid(
            "Start on first boot is for Windows machines",
            Some("Install without it; the agent registers right away."),
        ));
    }
    let (st2, m2, by) = (st.clone(), m.clone(), user.0.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::InstallAgent,
            machine: &m,
            message: format!("Waiting to install the agent on {}", m.name),
            steps: jobs::install_steps(true),
            action: "agent.install",
            detail: serde_json::json!({ "profile_id": req.profile_id, "start_on_first_boot": start_on_first_boot }),
        },
        move |ctx| async move {
            let opts = jobs::InstallOpts {
                snapshot: true,
                start_on_first_boot,
            };
            let msg = match jobs::install(
                &st2,
                &ctx,
                jobs::InstallRequest {
                    provider: &provider,
                    machine: &m2,
                    profile: &p,
                    by: &by,
                    step_base: 0,
                    opts,
                },
            )
            .await
            {
                Ok(msg) => msg,
                Err(e) => return Err(crate::guest::explain_no_agent(&st2, &m2, e).await),
            };
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

struct AgentJobSpec<'a> {
    machine_id: Uuid,
    kind: JobKind,
    action: &'a str,
    verb: &'a str,
    steps: Vec<String>,
}

/// Shared submission path for uninstall, status check, and log collection jobs.
async fn agent_job<F, Fut>(
    st: &AppState,
    user: &CurrentUser,
    spec: AgentJobSpec<'_>,
    work: F,
) -> LabResult<Job>
where
    F: FnOnce(AppState, crate::jobs::JobCtx, Arc<dyn lab_core::Provider>, Machine) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = LabResult<()>> + Send + 'static,
{
    let m = load_usable(st, user, spec.machine_id).await?;
    jobs::check_can_run(&m)?;
    st.jobs.ensure_idle(spec.machine_id)?;
    let provider = node_for_machine(st, &m).await?.provider();
    let (st2, m2) = (st.clone(), m.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: spec.kind,
            machine: &m,
            message: format!("Waiting to {} on {}", spec.verb, m.name),
            steps: spec.steps,
            action: spec.action,
            detail: serde_json::json!({}),
        },
        move |ctx| async move {
            let (st3, m3) = (st2.clone(), m2.clone());
            match work(st2, ctx, provider, m2).await {
                Ok(()) => Ok(()),
                Err(e) => Err(crate::guest::explain_no_agent(&st3, &m3, e).await),
            }
        },
    )
    .await
}

pub async fn uninstall_agent(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    agent_job(
        st,
        user,
        AgentJobSpec {
            machine_id: id,
            kind: JobKind::UninstallAgent,
            action: "agent.uninstall",
            verb: "uninstall the agent",
            steps: jobs::uninstall_steps(),
        },
        |st, ctx, p, m| async move {
            let msg = jobs::uninstall(&st, &ctx, &p, &m).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

pub async fn check_agent(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    agent_job(
        st,
        user,
        AgentJobSpec {
            machine_id: id,
            kind: JobKind::CheckAgent,
            action: "agent.check",
            verb: "check the agent",
            steps: jobs::check_steps(),
        },
        |st, ctx, p, m| async move {
            let msg = jobs::check(&st, &ctx, &p, &m).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

pub async fn collect_logs(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    agent_job(
        st,
        user,
        AgentJobSpec {
            machine_id: id,
            kind: JobKind::CollectLogs,
            action: "agent.collect_logs",
            verb: "collect the agent's logs",
            steps: logs::steps(),
        },
        |st, ctx, p, m| async move {
            let msg = logs::collect(&st, &ctx, &p, &m).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

/// Open the newest collected-logs zip file along with its byte length and suggested filename.
pub async fn open_logs_zip(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    job_id: Uuid,
) -> LabResult<(tokio::fs::File, u64, String)> {
    let m = load_usable(st, user, id).await?;
    let gone = || LabError::not_found("Those logs (only the newest collection is kept)");
    if agent::logs_job(&st.db, id).await? != Some(job_id) {
        return Err(gone());
    }
    let path = agent::logs_zip(&st.config.data_dir, id, job_id);
    let f = tokio::fs::File::open(&path).await.map_err(|_| gone())?;
    let len = f.metadata().await.map_err(internal)?.len();
    let name = format!(
        "agent-logs-{}-{}.zip",
        m.name,
        db::fmt_ts(db::now()).chars().take(10).collect::<String>()
    );
    Ok((f, len, name))
}

async fn guided_profile(
    st: &AppState,
    m: &Machine,
    profile_id: Uuid,
) -> LabResult<(ProfileRecord, Vec<String>)> {
    let p = agent::require_profile(&st.db, profile_id).await?;
    let method = agent::method_for(&p.methods, &m.os);
    if method.method != AgentMethod::Guided {
        return Err(LabError::invalid(
            format!(
                "Profile \"{}\" doesn't use guided steps for {}",
                p.name,
                agent::os_label(&m.os)
            ),
            Some(if method.method == AgentMethod::Automatic {
                "Use Install on the Agent tab instead."
            } else {
                "An admin can switch it to Guided and write the steps on the Agent profiles page."
            }),
        ));
    }
    if method.steps.is_empty() {
        return Err(LabError::invalid(
            agent::NO_STEPS,
            Some("Ask an admin to write them on the Agent profiles page."),
        ));
    }
    let steps = method.steps.clone();
    if m.agent_profile_id != Some(p.id) {
        agent::clear_steps(&st.db, m.id).await?;
        db::set_agent_profile(&st.db, m.id, Some(p.id)).await?;
    }
    Ok((p, steps))
}

async fn settle_guided(
    st: &AppState,
    user: &CurrentUser,
    m: &Machine,
    steps: usize,
) -> LabResult<MachineAgent> {
    let done = agent::done_steps(&st.db, m.id).await?;
    let all = (0..steps as u32).all(|i| done.contains_key(&i));
    let state = if all {
        AgentState::Installed
    } else {
        AgentState::NotInstalled
    };
    if state != m.agent_state {
        db::set_agent_state(&st.db, m.id, state, None).await?;
        let msg = if all {
            format!(
                "{} ticked the last guided step: the agent is installed.",
                user.0.login
            )
        } else {
            format!("{} of {steps} guided steps done.", done.len())
        };
        agent::set_details(&st.db, m.id, Some(&msg), None).await?;
        if all {
            audit_machine(st, user, "agent.guided_complete", m, serde_json::json!({})).await?;
        }
    }
    let m = emit_machine(st, m.id).await?;
    agent::machine_agent(&st.db, &m).await
}

pub async fn guided_step(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuidedStepRequest,
) -> LabResult<MachineAgent> {
    let m = load_usable(st, user, id).await?;
    let (_, steps) = guided_profile(st, &m, req.profile_id).await?;
    if req.index as usize >= steps.len() {
        return Err(LabError::invalid(
            format!(
                "There's no step {} (the checklist has {})",
                req.index + 1,
                steps.len()
            ),
            Some("Refresh the page: an admin may have changed the steps."),
        ));
    }
    agent::set_step(
        &st.db,
        id,
        req.index,
        req.done.then_some(user.0.login.as_str()),
    )
    .await?;
    let m = load_visible(st, user, id).await?;
    settle_guided(st, user, &m, steps.len()).await
}

pub async fn guided_complete(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuidedCompleteRequest,
) -> LabResult<MachineAgent> {
    let m = load_usable(st, user, id).await?;
    let (_, steps) = guided_profile(st, &m, req.profile_id).await?;
    for i in 0..steps.len() as u32 {
        agent::set_step(&st.db, id, i, Some(&user.0.login)).await?;
    }
    let m = load_visible(st, user, id).await?;
    settle_guided(st, user, &m, steps.len()).await
}

/// Validate a create-machine wizard's agent profile choice up front.
pub async fn check_create_choice(
    st: &AppState,
    os: &OsFamily,
    profile_id: Uuid,
) -> LabResult<ProfileRecord> {
    let p = agent::require_profile(&st.db, profile_id).await?;
    let method = agent::method_for(&p.methods, os);
    match method.method {
        AgentMethod::Off => Err(LabError::invalid(
            format!(
                "Profile \"{}\" has no agent installer for {}",
                p.name,
                agent::os_label(os)
            ),
            Some("Pick \"No agent\", or ask an admin to set it up on the Agent profiles page."),
        )),
        AgentMethod::Automatic
            if !matches!(os, OsFamily::Windows | OsFamily::Linux | OsFamily::MacOs) =>
        {
            Err(LabError::unsupported_with_hint(
                format!(
                    "Installing the agent automatically on {}",
                    agent::os_label(os)
                ),
                "Automatic installs work on Windows, Linux and macOS machines. Pick \"No agent\", or a profile with guided steps.",
            ))
        }
        AgentMethod::Automatic
            if method.installer.is_none()
                && method.source != lab_core::InstallerSource::Download =>
        {
            Err(LabError::invalid(
                format!(
                    "Profile \"{}\" has no {} installer uploaded yet",
                    p.name,
                    agent::os_label(os)
                ),
                Some("Pick \"No agent\", or ask an admin to upload it on the Agent profiles page."),
            ))
        }
        _ => Ok(p),
    }
}
