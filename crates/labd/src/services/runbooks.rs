//! Domain services for standalone Runbook Scripts (ADR-0008).

use std::collections::{BTreeMap, BTreeSet};

use lab_core::{
    CreateRunbookRequest, Job, JobKind, LabError, LabResult, MachineState, PackSource,
    ResourceScope, RunRunbookRequest, RunbookManifest, RunbookRunResult, RunbookScript,
    UpdateRunbookRequest, validate_bound_params,
};
use tokio::fs::File;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::internal;
use crate::packs::jobs::run_runbook;
use crate::packs::store::{
    self, ResourceAccessSpec, can_manage_resource, can_see_runbook_scripts,
    can_see_runbook_secrets, can_view_runbook, require_not_viewer, resolve_create_access,
    resolve_update_access, sanitize_runbook_for_caller,
};
use crate::packs::{os_label, runbook_bundle_zip, runbook_result_json};
use crate::services::machines::{
    AuditedJobSpec, audited_job, load_usable, load_visible, node_for_machine,
};
use crate::services::packs::ImportAccessOptions;
use crate::state::AppState;

fn runbook_access_spec(rb: &RunbookScript) -> ResourceAccessSpec {
    ResourceAccessSpec {
        scope: rb.scope,
        owner_id: rb.owner_id,
        visibility: rb.visibility,
        allowed_roles: rb.allowed_roles.clone(),
        allowed_group_ids: rb.allowed_group_ids.clone(),
        shared_user_ids: rb.shared_user_ids.clone(),
    }
}

async fn require_visible_runbook(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<RunbookScript> {
    let rb = store::require_runbook(&st.db, id).await?;
    if !can_view_runbook(&rb, user) {
        return Err(LabError::not_found(format!("Runbook {id}")));
    }
    Ok(rb)
}

async fn resolve_visible_runbook_by_slug_or_id(
    st: &AppState,
    user: &CurrentUser,
    slug_or_id: &str,
) -> LabResult<RunbookScript> {
    if let Ok(id) = Uuid::parse_str(slug_or_id.trim()) {
        return require_visible_runbook(st, user, id).await;
    }
    let candidates: Vec<RunbookScript> = store::list_runbooks_by_slug(&st.db, slug_or_id)
        .await?
        .into_iter()
        .filter(|rb| can_view_runbook(rb, user))
        .collect();
    if candidates.is_empty() {
        return Err(LabError::not_found(format!("Runbook '{slug_or_id}'")));
    }
    // Prefer caller's own personal runbook, then global runbook, then unique shared runbook.
    if let Some(own) = candidates
        .iter()
        .find(|rb| rb.owner_id == Some(user.0.id))
        .cloned()
    {
        return Ok(own);
    }
    if let Some(global) = candidates
        .iter()
        .find(|rb| rb.scope == ResourceScope::Global)
        .cloned()
    {
        return Ok(global);
    }
    if candidates.len() == 1 {
        return Ok(candidates.into_iter().next().unwrap_or_else(|| {
            unreachable!("checked candidates.len() == 1");
        }));
    }
    Err(LabError::conflict(
        format!("Multiple shared runbooks match slug '{slug_or_id}'"),
        Some("Invoke the runbook by its UUID instead of its slug."),
    ))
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
        .filter(|rb| can_view_runbook(rb, user))
        .map(|rb| sanitize_runbook_for_caller(rb, user))
        .collect())
}

pub async fn get_runbook(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<RunbookScript> {
    let rb = require_visible_runbook(st, user, id).await?;
    Ok(sanitize_runbook_for_caller(rb, user))
}

pub async fn create_runbook(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateRunbookRequest,
) -> LabResult<RunbookScript> {
    let access = resolve_create_access(
        user,
        req.scope,
        req.visibility,
        req.allowed_roles.as_deref(),
        req.allowed_group_ids.as_deref(),
        req.shared_user_ids.as_deref(),
    )?;
    req.manifest.validate()?;
    validate_bound_params(
        &req.manifest.params,
        &BTreeMap::new(),
        &BTreeSet::new(),
        &req.secrets,
        None,
        false,
    )?;
    let rb = store::insert_runbook_with_access(
        &st.db,
        &st.secrets,
        &req.manifest,
        PackSource::Ui,
        &req.secrets,
        &access,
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
            "scope": rb.scope,
            "owner_id": rb.owner_id,
            "visibility": rb.visibility,
            "allowed_roles": rb.allowed_roles,
            "allowed_group_ids": rb.allowed_group_ids,
            "shared_user_ids": rb.shared_user_ids,
        }),
    )
    .await?;
    Ok(sanitize_runbook_for_caller(rb, user))
}

pub async fn import_runbook_toml(
    st: &AppState,
    user: &CurrentUser,
    raw_toml: &str,
    opts: &ImportAccessOptions,
) -> LabResult<RunbookScript> {
    let access = resolve_create_access(
        user,
        opts.scope,
        opts.visibility,
        opts.allowed_roles.as_deref(),
        opts.allowed_group_ids.as_deref(),
        opts.shared_user_ids.as_deref(),
    )?;
    let manifest = RunbookManifest::from_toml(raw_toml)?;
    manifest.validate()?;
    let rb = if let Some(existing) =
        store::get_runbook_by_slug_in_scope(&st.db, &manifest.slug, access.scope, access.owner_id)
            .await?
    {
        if existing.source == PackSource::Gitops {
            return Err(LabError::conflict(
                format!(
                    "Runbook '{}' is managed via packs_dir (gitops) and is read-only",
                    existing.slug
                ),
                Some("Edit the .runbook.toml file in packs_dir and run POST /api/packs/sync."),
            ));
        }
        if !can_manage_resource(existing.scope, existing.owner_id, user) {
            return Err(LabError::forbidden(
                format!(
                    "You do not have permission to update runbook '{}'",
                    existing.slug
                ),
                None,
            ));
        }
        let existing_access = runbook_access_spec(&existing);
        let merged = resolve_update_access(
            &existing_access,
            opts.visibility,
            opts.allowed_roles.as_deref(),
            opts.allowed_group_ids.as_deref(),
            opts.shared_user_ids.as_deref(),
        )?;
        store::update_runbook_with_access(
            &st.db,
            &st.secrets,
            existing.id,
            &manifest,
            None,
            &[],
            &merged,
        )
        .await?
    } else {
        store::insert_runbook_with_access(
            &st.db,
            &st.secrets,
            &manifest,
            PackSource::Imported,
            &BTreeMap::new(),
            &access,
        )
        .await?
    };
    audit_runbook(
        st,
        user,
        "runbook.import",
        rb.id,
        serde_json::json!({
            "slug": rb.slug,
            "name": rb.name,
            "scope": rb.scope,
            "owner_id": rb.owner_id,
            "visibility": rb.visibility,
            "allowed_roles": rb.allowed_roles,
            "allowed_group_ids": rb.allowed_group_ids,
            "shared_user_ids": rb.shared_user_ids,
        }),
    )
    .await?;
    Ok(sanitize_runbook_for_caller(rb, user))
}

pub async fn export_runbook_toml(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<(String, String)> {
    user.require_human_session()?;
    let rb = require_visible_runbook(st, user, id).await?;
    if !can_see_runbook_scripts(&rb, user) {
        return Err(LabError::forbidden(
            "You do not have permission to export this runbook",
            None,
        ));
    }
    let toml = rb.manifest.to_toml()?;
    Ok((format!("{}.runbook.toml", rb.slug), toml))
}

pub async fn update_runbook(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UpdateRunbookRequest,
) -> LabResult<RunbookScript> {
    user.require_human_session()?;
    require_not_viewer(user, "update runbooks")?;
    let existing = require_visible_runbook(st, user, id).await?;
    if !can_manage_resource(existing.scope, existing.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to edit runbook '{}'",
                existing.slug
            ),
            None,
        ));
    }
    let touches_secrets = req.secrets.is_some() || !req.clear_secrets.is_empty();
    if touches_secrets && !can_see_runbook_secrets(&existing, user) {
        return Err(LabError::forbidden(
            "Only the runbook owner may modify secrets on a personal runbook",
            None,
        ));
    }
    if existing.source == PackSource::Gitops && req.manifest.is_some() {
        return Err(LabError::conflict(
            format!(
                "Runbook '{}' is managed via packs_dir (gitops); its manifest is read-only",
                existing.slug
            ),
            Some(
                "Edit the .runbook.toml file in packs_dir (secrets and sharing settings may still be updated via API).",
            ),
        ));
    }
    let existing_access = runbook_access_spec(&existing);
    let updated_access = resolve_update_access(
        &existing_access,
        req.visibility,
        req.allowed_roles.as_deref(),
        req.allowed_group_ids.as_deref(),
        req.shared_user_ids.as_deref(),
    )?;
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
    let updated = store::update_runbook_with_access(
        &st.db,
        &st.secrets,
        id,
        &manifest,
        req.secrets.as_ref(),
        &req.clear_secrets,
        &updated_access,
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
            "scope": updated.scope,
            "owner_id": updated.owner_id,
            "visibility": updated.visibility,
            "allowed_roles": updated.allowed_roles,
            "allowed_group_ids": updated.allowed_group_ids,
            "shared_user_ids": updated.shared_user_ids,
        }),
    )
    .await?;
    Ok(sanitize_runbook_for_caller(updated, user))
}

pub async fn delete_runbook(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<()> {
    user.require_human_session()?;
    require_not_viewer(user, "delete runbooks")?;
    let existing = require_visible_runbook(st, user, id).await?;
    if !can_manage_resource(existing.scope, existing.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to delete runbook '{}'",
                existing.slug
            ),
            None,
        ));
    }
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
        serde_json::json!({
            "slug": existing.slug,
            "name": existing.name,
            "scope": existing.scope,
            "owner_id": existing.owner_id,
        }),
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
    require_not_viewer(user, "run runbooks")?;
    let m = load_usable(st, user, machine_id).await?;
    crate::services::packs::require_managed(&m, "running runbooks")?;
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("{} is not running", m.name),
            Some("Start the machine first, then try again."),
        ));
    }
    crate::services::packs::require_hitl_unpaused(st, m.id).await?;
    let rb = resolve_visible_runbook_by_slug_or_id(st, user, slug).await?;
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
