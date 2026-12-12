//! Domain services for standalone Runbook Scripts (ADR-0008).

use std::collections::{BTreeMap, BTreeSet};

use lab_core::{
    CreateRunbookRequest, Job, JobKind, LabError, LabResult, MachineState, PackSource,
    RunRunbookRequest, RunbookManifest, RunbookRunResult, RunbookScript, UpdateRunbookRequest,
    validate_bound_params,
};
use tokio::fs::File;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::internal;
use crate::packs::jobs::run_runbook;
use crate::packs::store::{self, sanitize_runbook_for_caller};
use crate::packs::{os_label, runbook_bundle_zip, runbook_result_json};
use crate::services::machines::{
    AuditedJobSpec, audited_job, load_usable, load_visible, node_for_machine,
};
use crate::state::AppState;

fn require_admin_human(user: &CurrentUser) -> LabResult<()> {
    user.require_human_session()?;
    user.require_admin()?;
    Ok(())
}

async fn audit_runbook(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    target_id: Uuid,
    detail: serde_json::Value,
) -> LabResult<()> {
    db::audit(
        &st.db,
        Some(&user.0),
        action,
        "runbook",
        Some(target_id.to_string()),
        user.audit_detail(detail),
    )
    .await
}

pub async fn list_runbooks(st: &AppState, user: &CurrentUser) -> LabResult<Vec<RunbookScript>> {
    let list = store::list_runbooks(&st.db).await?;
    Ok(list
        .into_iter()
        .map(|rb| sanitize_runbook_for_caller(rb, user))
        .collect())
}

pub async fn get_runbook(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<RunbookScript> {
    let rb = store::require_runbook(&st.db, id).await?;
    Ok(sanitize_runbook_for_caller(rb, user))
}

pub async fn create_runbook(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateRunbookRequest,
) -> LabResult<RunbookScript> {
    require_admin_human(user)?;
    req.manifest.validate()?;
    validate_bound_params(
        &req.manifest.params,
        &BTreeMap::new(),
        &BTreeSet::new(),
        &req.secrets,
        None,
        false,
    )?;
    let rb = store::insert_runbook(
        &st.db,
        &st.secrets,
        &req.manifest,
        PackSource::Ui,
        &req.secrets,
    )
    .await?;
    audit_runbook(
        st,
        user,
        "runbook.create",
        rb.id,
        serde_json::json!({
            "slug": rb.slug,
            "name": rb.name,
            "secret_keys_set": rb.secret_keys_set,
        }),
    )
    .await?;
    Ok(rb)
}

pub async fn import_runbook_toml(
    st: &AppState,
    user: &CurrentUser,
    raw_toml: &str,
) -> LabResult<RunbookScript> {
    require_admin_human(user)?;
    let manifest = RunbookManifest::from_toml(raw_toml)?;
    manifest.validate()?;
    let rb = if let Some(existing) = store::get_runbook_by_slug(&st.db, &manifest.slug).await? {
        if existing.source == PackSource::Gitops {
            return Err(LabError::conflict(
                format!(
                    "Runbook '{}' is managed via packs_dir (gitops) and is read-only",
                    existing.slug
                ),
                Some("Edit the .runbook.toml file in packs_dir and run POST /api/packs/sync."),
            ));
        }
        store::update_runbook(&st.db, &st.secrets, existing.id, &manifest, None, &[]).await?
    } else {
        store::insert_runbook(
            &st.db,
            &st.secrets,
            &manifest,
            PackSource::Imported,
            &BTreeMap::new(),
        )
        .await?
    };
    audit_runbook(
        st,
        user,
        "runbook.import",
        rb.id,
        serde_json::json!({ "slug": rb.slug, "name": rb.name }),
    )
    .await?;
    Ok(rb)
}

pub async fn export_runbook_toml(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<(String, String)> {
    require_admin_human(user)?;
    let rb = store::require_runbook(&st.db, id).await?;
    let toml = rb.manifest.to_toml()?;
    Ok((format!("{}.runbook.toml", rb.slug), toml))
}

pub async fn update_runbook(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UpdateRunbookRequest,
) -> LabResult<RunbookScript> {
    require_admin_human(user)?;
    let existing = store::require_runbook(&st.db, id).await?;
    if existing.source == PackSource::Gitops && req.manifest.is_some() {
        return Err(LabError::conflict(
            format!(
                "Runbook '{}' is managed via packs_dir (gitops); its manifest is read-only",
                existing.slug
            ),
            Some(
                "Edit the .runbook.toml file in packs_dir (secrets may still be updated via API).",
            ),
        ));
    }
    let manifest = req.manifest.clone().unwrap_or(existing.manifest);
    manifest.validate()?;
    let empty = BTreeMap::new();
    let new_secrets = req.secrets.as_ref().unwrap_or(&empty);
    validate_bound_params(
        &manifest.params,
        &BTreeMap::new(),
        &BTreeSet::new(),
        new_secrets,
        None,
        false,
    )?;
    let updated = store::update_runbook(
        &st.db,
        &st.secrets,
        id,
        &manifest,
        req.secrets.as_ref(),
        &req.clear_secrets,
    )
    .await?;
    audit_runbook(
        st,
        user,
        "runbook.update",
        updated.id,
        serde_json::json!({
            "slug": updated.slug,
            "name": updated.name,
            "secret_keys_set": updated.secret_keys_set,
        }),
    )
    .await?;
    Ok(updated)
}

pub async fn delete_runbook(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<()> {
    require_admin_human(user)?;
    let existing = store::require_runbook(&st.db, id).await?;
    if existing.source == PackSource::Gitops {
        return Err(LabError::conflict(
            format!(
                "Runbook '{}' is managed via packs_dir (gitops) and cannot be deleted via API",
                existing.slug
            ),
            Some("Remove its .runbook.toml file from packs_dir and run POST /api/packs/sync."),
        ));
    }
    store::delete_runbook(&st.db, id).await?;
    audit_runbook(
        st,
        user,
        "runbook.delete",
        id,
        serde_json::json!({ "slug": existing.slug, "name": existing.name }),
    )
    .await
}

pub async fn start_run_runbook(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    slug: &str,
    req: &RunRunbookRequest,
) -> LabResult<Job> {
    let m = load_usable(st, user, machine_id).await?;
    crate::services::packs::require_managed(&m, "running runbooks")?;
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("{} is not running", m.name),
            Some("Start the machine first, then try again."),
        ));
    }
    crate::services::packs::require_hitl_unpaused(st, m.id).await?;
    let rb = store::get_runbook_by_slug(&st.db, slug)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Runbook '{slug}'")))?;
    if rb.manifest.os.get(m.os).is_none() {
        return Err(LabError::invalid(
            format!(
                "runbook '{}' is not supported on {}",
                rb.slug,
                os_label(m.os)
            ),
            None,
        ));
    }
    let secrets_present: BTreeSet<String> = rb.secret_keys_set.iter().cloned().collect();
    validate_bound_params(
        &rb.manifest.params,
        &req.params,
        &secrets_present,
        &BTreeMap::new(),
        Some(m.os),
        true,
    )?;

    let provider = node_for_machine(st, &m).await?.provider();
    let (st2, m2, rb2, params2, by) = (
        st.clone(),
        m.clone(),
        rb.clone(),
        req.params.clone(),
        user.0.clone(),
    );
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::RunRunbook,
            machine: &m,
            message: format!("Waiting to run runbook '{}' on {}", rb.name, m.name),
            steps: vec![],
            action: "runbook.run",
            detail: serde_json::json!({
                "runbook_id": rb.id,
                "runbook_slug": rb.slug,
            }),
        },
        move |ctx| async move {
            let msg = run_runbook(&st2, &ctx, &provider, &m2, &rb2, &params2, &by).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

pub async fn get_runbook_result(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    job_id: Uuid,
) -> LabResult<RunbookRunResult> {
    let m = load_visible(st, user, machine_id).await?;
    user.check_machine_prefix(&m)?;
    let path = runbook_result_json(&st.config.data_dir, machine_id, job_id);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| LabError::not_found(format!("Runbook result for job {job_id}")))?;
    serde_json::from_slice(&bytes).map_err(internal)
}

pub async fn open_runbook_bundle_zip(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    job_id: Uuid,
) -> LabResult<(File, u64, String)> {
    let m = load_visible(st, user, machine_id).await?;
    user.check_machine_prefix(&m)?;
    let path = runbook_bundle_zip(&st.config.data_dir, machine_id, job_id);
    let file = File::open(&path)
        .await
        .map_err(|_| LabError::not_found(format!("Runbook bundle for job {job_id}")))?;
    let len = file.metadata().await.map_err(internal)?.len();
    let name = format!("{}-runbook-{job_id}.zip", m.name);
    Ok((file, len, name))
}
