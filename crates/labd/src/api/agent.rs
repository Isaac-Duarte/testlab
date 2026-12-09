//! ControlUp agent (WP-11): agent profiles (admins manage; members see names and which
//! method each OS uses), the admin-only and audited registration-code reveal, and the
//! per-machine agent: install / uninstall / check status / collect logs (jobs, for anyone
//! who may use the machine) and the guided-install checklist.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use futures_util::StreamExt;
use lab_core::{
    AgentMethod, AgentOsMethodInput, AgentProfile, AgentState, CreateAgentProfileRequest,
    GuidedCompleteRequest, GuidedStepRequest, InstallAgentRequest, InstallerFile, Job, JobKind,
    LabError, LabResult, Machine, MachineAgent, OsFamily, RevealCodeResponse,
    UpdateAgentProfileRequest, UploadInstallerQuery,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use super::machines::{emit_machine, load_usable, load_visible, provider_for};
use crate::agent::{self, ProfileRecord, jobs, logs};
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult, internal};
use crate::state::AppState;

pub use crate::agent::installer::MAX_INSTALLER_BYTES;

/// Parse a JSON body without echoing its values in the error (it may hold a code).
fn parse_body<T: DeserializeOwned>(body: &Bytes) -> LabResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        let what = match e.classify() {
            serde_json::error::Category::Data => {
                // Data errors name the field but quote the value: keep only the field part.
                let t = e.to_string();
                match t.find("missing field") {
                    Some(i) => t[i..].split(" at line").next().unwrap_or("").to_owned(),
                    None => "a field has the wrong type or value".to_owned(),
                }
            }
            _ => "it isn't valid JSON".to_owned(),
        };
        LabError::invalid(
            format!("Invalid request body: {what}"),
            Some("Check the request against /api/openapi.json."),
        )
    })
}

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

/// What changed, for the audit log (never the tenant or code values).
fn method_audit(input: &Option<AgentOsMethodInput>) -> serde_json::Value {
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

/// Every agent profile. Members get names and per-OS methods only.
#[utoipa::path(get, path = "/api/agent-profiles", tag = "agent",
    responses((status = 200, body = Vec<AgentProfile>)))]
pub async fn list_profiles(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<AgentProfile>>> {
    let usage = agent::profile_usage(&st.db).await?;
    Ok(ApiJson(
        agent::list_profiles(&st.db)
            .await?
            .iter()
            .map(|p| {
                p.to_api(
                    user.is_admin(),
                    usage.get(&p.id.to_string()).copied().unwrap_or(0),
                )
            })
            .collect(),
    ))
}

#[utoipa::path(get, path = "/api/agent-profiles/{id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    responses((status = 200, body = AgentProfile), (status = 404, body = lab_core::ApiError)))]
pub async fn get_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<AgentProfile>> {
    let p = agent::require_profile(&st.db, id).await?;
    Ok(ApiJson(view(&st, &user, &p).await?))
}

/// Admins: a new profile. Omitted OSes get the defaults (Windows automatic msiexec, Linux
/// off, ChromeOS guided without steps, macOS off). The code is stored encrypted.
#[utoipa::path(post, path = "/api/agent-profiles", tag = "agent",
    request_body = CreateAgentProfileRequest,
    responses((status = 201, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn create_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<AgentProfile>)> {
    user.require_admin()?;
    let req: CreateAgentProfileRequest = parse_body(&body)?;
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
        (OsFamily::ChromeOs, &req.chrome_os),
        (OsFamily::MacOs, &req.mac_os),
    ] {
        if let Some(i) = input {
            let m = agent::apply_input(agent::method_for(&methods, &os), &os, i)?;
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
        &st,
        &user,
        "agent_profile.create",
        &p,
        serde_json::json!({
            "group": p.group,
            "proxy": p.proxy,
            "proxy_test_ip": p.proxy_test_ip,
            "windows": method_audit(&req.windows),
            "linux": method_audit(&req.linux),
            "chrome_os": method_audit(&req.chrome_os),
            "mac_os": method_audit(&req.mac_os),
        }),
    )
    .await?;
    Ok((StatusCode::CREATED, ApiJson(view(&st, &user, &p).await?)))
}

/// Admins: change a profile. A new `code` replaces the stored one.
#[utoipa::path(patch, path = "/api/agent-profiles/{id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    request_body = UpdateAgentProfileRequest,
    responses((status = 200, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn update_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<AgentProfile>> {
    user.require_admin()?;
    let req: UpdateAgentProfileRequest = parse_body(&body)?;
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
        (OsFamily::ChromeOs, &req.chrome_os),
        (OsFamily::MacOs, &req.mac_os),
    ] {
        if let Some(i) = input {
            let m = agent::apply_input(agent::method_for(&p.methods, &os), &os, i)?;
            *agent::method_for_mut(&mut p.methods, &os) = m;
        }
    }
    p.updated_at = db::now();
    p.updated_by = Some(user.0.login.clone());
    agent::update_profile(&st.db, &p).await?;
    audit_profile(
        &st,
        &user,
        "agent_profile.update",
        &p,
        serde_json::json!({
            "renamed": req.name.is_some(),
            "tenant_changed": req.tenant.is_some(),
            "code_changed": req.code.is_some(),
            "group": req.group,
            "proxy": req.proxy,
            "proxy_test_ip": req.proxy_test_ip,
            "windows": method_audit(&req.windows),
            "linux": method_audit(&req.linux),
            "chrome_os": method_audit(&req.chrome_os),
            "mac_os": method_audit(&req.mac_os),
        }),
    )
    .await?;
    Ok(ApiJson(view(&st, &user, &p).await?))
}

/// Admins: delete a profile and its installers. Machines that used it keep their agent;
/// they just no longer point at a profile.
#[utoipa::path(delete, path = "/api/agent-profiles/{id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    responses((status = 204), (status = 403, body = lab_core::ApiError)))]
pub async fn delete_profile(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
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
        )
        .into());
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
    audit_profile(
        &st,
        &user,
        "agent_profile.delete",
        &p,
        serde_json::json!({}),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Admins: show the registration code. Every reveal is audit-logged (ADR-0002 #6).
#[utoipa::path(post, path = "/api/agent-profiles/{id}/reveal-code", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id")),
    responses((status = 200, body = RevealCodeResponse), (status = 403, body = lab_core::ApiError)))]
pub async fn reveal_code(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<RevealCodeResponse>> {
    if !user.is_admin() {
        return Err(LabError::forbidden(
            "Only admins can see a registration code",
            Some("Installs don't need it. Ask an admin if you do."),
        )
        .into());
    }
    let p = agent::require_profile(&st.db, id).await?;
    let code = p.open_code(&st.secrets)?;
    audit_profile(
        &st,
        &user,
        "agent_profile.reveal_code",
        &p,
        serde_json::json!({}),
    )
    .await?;
    Ok(ApiJson(RevealCodeResponse { code }))
}

/// Admins: upload the installer for one OS (the raw file as the body). Replaces any
/// earlier installer for that OS.
#[utoipa::path(put, path = "/api/agent-profiles/{id}/installers/{os}", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id"),
        ("os" = String, Path, description = "windows, linux, chrome_os or mac_os"),
        UploadInstallerQuery),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses((status = 200, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn upload_installer(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
    ApiQuery(q): ApiQuery<UploadInstallerQuery>,
    body: Body,
) -> AppResult<ApiJson<AgentProfile>> {
    user.require_admin()?;
    let os = agent::parse_os(&os)?;
    let file_name = agent::validate_file_name(&q.file_name)?;
    let p = agent::require_profile(&st.db, id).await?;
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
            return Err(e.into());
        }
    };
    // Uploading switches the OS to "use the uploaded installer".
    let _ = p;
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
        &st,
        &user,
        "agent_profile.upload_installer",
        &p2,
        serde_json::json!({ "os": agent::os_key(&os), "file_name": file_name, "size_bytes": size, "sha256": sha256 }),
    )
    .await?;
    Ok(ApiJson(view(&st, &user, &p2).await?))
}

/// Admins: download the latest installer for one OS from the profile's download address
/// (ControlUp's official one by default), check it, and keep it. Switches the OS to
/// "download latest" (installs then refresh it when it's a day old).
#[utoipa::path(post, path = "/api/agent-profiles/{id}/installers/{os}/download", tag = "agent",
    params(("id" = Uuid, Path, description = "Profile id"),
        ("os" = String, Path, description = "windows, linux or mac_os")),
    responses((status = 200, body = AgentProfile), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError), (status = 502, body = lab_core::ApiError)))]
pub async fn download_installer(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, os)): ApiPath<(Uuid, String)>,
) -> AppResult<ApiJson<AgentProfile>> {
    user.require_admin()?;
    let os = agent::parse_os(&os)?;
    let p = agent::require_profile(&st.db, id).await?;
    let mut url = agent::method_for(&p.methods, &os).download_url.clone();
    if url.trim().is_empty() {
        url = agent::default_method(&os).download_url;
    }
    if url.trim().is_empty() {
        return Err(LabError::invalid(
            format!("There's nothing to download for {}", agent::os_label(&os)),
            Some("Upload the installer instead."),
        )
        .into());
    }
    let (mut p2, file) =
        agent::installer::download(&st.db, &st.config.data_dir, id, &os, &url, &user.0.login)
            .await?;
    agent::method_for_mut(&mut p2.methods, &os).download_url = url.clone();
    p2.updated_at = db::now();
    p2.updated_by = Some(user.0.login.clone());
    agent::update_profile(&st.db, &p2).await?;
    audit_profile(
        &st,
        &user,
        "agent_profile.download_installer",
        &p2,
        serde_json::json!({ "os": agent::os_key(&os), "url": url, "file_name": file.file_name,
            "size_bytes": file.size_bytes, "sha256": file.sha256 }),
    )
    .await?;
    Ok(ApiJson(view(&st, &user, &p2).await?))
}

// ---------- machines ----------

#[utoipa::path(get, path = "/api/machines/{id}/agent", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = MachineAgent), (status = 404, body = lab_core::ApiError)))]
pub async fn machine_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<MachineAgent>> {
    let m = load_visible(&st, &user, id).await?;
    Ok(ApiJson(agent::machine_agent(&st.db, &m).await?))
}

async fn audit_machine(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    m: &Machine,
    detail: serde_json::Value,
) -> LabResult<()> {
    super::machines::audit(st, user, action, m, detail).await
}

/// Install the agent (Windows, Linux): takes a "before-agent" snapshot first, then copies
/// the installer in and runs the profile's silent-install command.
#[utoipa::path(post, path = "/api/machines/{id}/agent/install", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = InstallAgentRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError),
        (status = 409, body = lab_core::ApiError, description = "Not running, or busy"),
        (status = 422, body = lab_core::ApiError, description = "Not a Windows or Linux machine")))]
pub async fn install_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<InstallAgentRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let m = load_usable(&st, &user, id).await?;
    let p = agent::require_profile(&st.db, req.profile_id).await?;
    jobs::check_profile(&p, &m)?;
    jobs::check_can_run(&m)?;
    st.jobs.ensure_idle(id)?;
    let provider = provider_for(&st, &m.provider)?;
    let start_on_first_boot = req.start_on_first_boot.unwrap_or(false);
    if start_on_first_boot && m.os != lab_core::OsFamily::Windows {
        return Err(LabError::invalid(
            "Start on first boot is for Windows machines",
            Some("Install without it; the agent registers right away."),
        )
        .into());
    }
    let (st2, m2, by) = (st.clone(), m.clone(), user.0.clone());
    let job = super::machines::audited_job(
        &st,
        &user,
        JobKind::InstallAgent,
        &m,
        format!("Waiting to install the agent on {}", m.name),
        jobs::install_steps(true),
        "agent.install",
        serde_json::json!({ "profile_id": req.profile_id, "start_on_first_boot": start_on_first_boot }),
        move |ctx| async move {
            let opts = jobs::InstallOpts {
                snapshot: true,
                start_on_first_boot,
            };
            let msg = match jobs::install(&st2, &ctx, &provider, &m2, &p, &by, 0, opts).await {
                Ok(msg) => msg,
                Err(e) => return Err(crate::guest::explain_no_agent(&st2, &m2, e).await),
            };
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Shared by uninstall / check / collect logs.
#[allow(clippy::too_many_arguments)]
async fn agent_job<F, Fut>(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    kind: JobKind,
    action: &str,
    verb: &str,
    steps: Vec<String>,
    work: F,
) -> AppResult<(StatusCode, ApiJson<Job>)>
where
    F: FnOnce(AppState, crate::jobs::JobCtx, Arc<dyn lab_core::Provider>, Machine) -> Fut
        + Send
        + 'static,
    Fut: std::future::Future<Output = LabResult<()>> + Send + 'static,
{
    let m = load_usable(st, user, id).await?;
    jobs::check_can_run(&m)?;
    st.jobs.ensure_idle(id)?;
    let provider = provider_for(st, &m.provider)?;
    let (st2, m2) = (st.clone(), m.clone());
    let job = super::machines::audited_job(
        st,
        user,
        kind,
        &m,
        format!("Waiting to {verb} on {}", m.name),
        steps,
        action,
        serde_json::json!({}),
        move |ctx| async move {
            let (st3, m3) = (st2.clone(), m2.clone());
            match work(st2, ctx, provider, m2).await {
                Ok(()) => Ok(()),
                // WP-26: right after a restart Windows is still starting.
                Err(e) => Err(crate::guest::explain_no_agent(&st3, &m3, e).await),
            }
        },
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

#[utoipa::path(post, path = "/api/machines/{id}/agent/uninstall", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn uninstall_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    agent_job(
        &st,
        &user,
        id,
        JobKind::UninstallAgent,
        "agent.uninstall",
        "uninstall the agent",
        jobs::uninstall_steps(),
        |st, ctx, p, m| async move {
            let msg = jobs::uninstall(&st, &ctx, &p, &m).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

#[utoipa::path(post, path = "/api/machines/{id}/agent/check", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn check_agent(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    agent_job(
        &st,
        &user,
        id,
        JobKind::CheckAgent,
        "agent.check",
        "check the agent",
        jobs::check_steps(),
        |st, ctx, p, m| async move {
            let msg = jobs::check(&st, &ctx, &p, &m).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

/// Collect the installer's and agent's logs into a zip (secrets scrubbed). Download it
/// from `logs.download_url` of `GET /api/machines/{id}/agent` when the job is done.
#[utoipa::path(post, path = "/api/machines/{id}/agent/logs", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn collect_logs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    agent_job(
        &st,
        &user,
        id,
        JobKind::CollectLogs,
        "agent.collect_logs",
        "collect the agent's logs",
        logs::steps(),
        |st, ctx, p, m| async move {
            let msg = logs::collect(&st, &ctx, &p, &m).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

/// Download the newest collected-logs zip.
#[utoipa::path(get, path = "/api/machines/{id}/agent/logs/{job_id}", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id"), ("job_id" = Uuid, Path, description = "The collect_logs job")),
    responses((status = 200, content_type = "application/zip", body = Vec<u8>),
        (status = 404, body = lab_core::ApiError)))]
pub async fn download_logs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, job_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<impl IntoResponse> {
    let m = load_usable(&st, &user, id).await?;
    let gone = || LabError::not_found("Those logs (only the newest collection is kept)");
    if agent::logs_job(&st.db, id).await? != Some(job_id) {
        return Err(gone().into());
    }
    let path = agent::logs_zip(&st.config.data_dir, id, job_id);
    let f = tokio::fs::File::open(&path).await.map_err(|_| gone())?;
    let len = f.metadata().await.map_err(internal)?.len();
    let name = format!(
        "agent-logs-{}-{}.zip",
        m.name,
        crate::db::fmt_ts(crate::db::now())
            .chars()
            .take(10)
            .collect::<String>()
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_owned()),
            (header::CONTENT_LENGTH, len.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(f)),
    ))
}

/// The machine's profile must use guided steps for its OS.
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
            if m.os == OsFamily::ChromeOs {
                agent::NO_CHROMEOS_STEPS
            } else {
                agent::NO_STEPS
            },
            Some("Ask an admin to write them on the Agent profiles page."),
        ));
    }
    let steps = method.steps.clone();
    if m.agent_profile_id != Some(p.id) {
        // Another profile's checklist doesn't carry over.
        agent::clear_steps(&st.db, m.id).await?;
        db::set_agent_profile(&st.db, m.id, Some(p.id)).await?;
    }
    Ok((p, steps))
}

/// Recompute the state from the checklist: every step ticked = installed.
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

/// Tick or untick one guided step. Ticking the last one marks the agent installed.
#[utoipa::path(post, path = "/api/machines/{id}/agent/guided-step", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = GuidedStepRequest,
    responses((status = 200, body = MachineAgent), (status = 400, body = lab_core::ApiError)))]
pub async fn guided_step(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuidedStepRequest>,
) -> AppResult<ApiJson<MachineAgent>> {
    let m = load_usable(&st, &user, id).await?;
    let (_, steps) = guided_profile(&st, &m, req.profile_id).await?;
    if req.index as usize >= steps.len() {
        return Err(LabError::invalid(
            format!(
                "There's no step {} (the checklist has {})",
                req.index + 1,
                steps.len()
            ),
            Some("Refresh the page: an admin may have changed the steps."),
        )
        .into());
    }
    agent::set_step(
        &st.db,
        id,
        req.index,
        req.done.then_some(user.0.login.as_str()),
    )
    .await?;
    let m = load_visible(&st, &user, id).await?;
    Ok(ApiJson(settle_guided(&st, &user, &m, steps.len()).await?))
}

/// Tick every guided step (marks the agent installed).
#[utoipa::path(post, path = "/api/machines/{id}/agent/guided-complete", tag = "agent",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = GuidedCompleteRequest,
    responses((status = 200, body = MachineAgent), (status = 400, body = lab_core::ApiError)))]
pub async fn guided_complete(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<GuidedCompleteRequest>,
) -> AppResult<ApiJson<MachineAgent>> {
    let m = load_usable(&st, &user, id).await?;
    let (_, steps) = guided_profile(&st, &m, req.profile_id).await?;
    for i in 0..steps.len() as u32 {
        agent::set_step(&st.db, id, i, Some(&user.0.login)).await?;
    }
    let m = load_visible(&st, &user, id).await?;
    Ok(ApiJson(settle_guided(&st, &user, &m, steps.len()).await?))
}

/// For the create job: validate the wizard's agent choice up front.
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
        AgentMethod::Automatic if !matches!(os, OsFamily::Windows | OsFamily::Linux) => {
            Err(LabError::unsupported_with_hint(
                format!(
                    "Installing the agent automatically on {}",
                    agent::os_label(os)
                ),
                "Automatic installs work on Windows and Linux machines for now. Pick \"No agent\", or a profile with guided steps.",
            ))
        }
        AgentMethod::Automatic if method.installer.is_none() => Err(LabError::invalid(
            format!(
                "Profile \"{}\" has no {} installer uploaded yet",
                p.name,
                agent::os_label(os)
            ),
            Some("Pick \"No agent\", or ask an admin to upload it on the Agent profiles page."),
        )),
        _ => Ok(p),
    }
}
