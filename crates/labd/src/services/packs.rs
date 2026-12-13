//! Domain services for Software Packs, Pack Profiles, Artifacts, Guided Checklists, and
//! per-machine pack lifecycle jobs (ADR-0008).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use axum::body::Body;
use lab_core::{
    CreatePackProfileRequest, CreatePackRequest, GuidedPackCompleteRequest, GuidedStepTickRequest,
    HealthState, InstallPackRequest, Job, JobKind, LabError, LabResult, MachinePackDetail,
    MachinePackInstallSpec, MachineState, OsFamily, PackArtifactInfo, PackManifest, PackMode,
    PackProfile, PackSource, PackSyncResponse, ResourceScope, ResourceVisibility,
    RevealPackSecretResponse, Role, RunPackActionRequest, SoftwarePack, SoftwarePackSummary,
    UpdatePackProfileRequest, UpdatePackRequest, validate_bound_params, validate_os_overrides,
};
use tokio::fs::File;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::internal;
use crate::packs::artifacts::{download_artifact, upload_artifact};
use crate::packs::jobs::{
    InstallPackJob, check_pack_health, install_pack, install_steps, resolve_env_for_existing,
    resolve_pack_params, run_pack_action, uninstall_pack, validate_pack_ready_for_create,
};
use crate::packs::logs::{collect_pack_logs, steps as log_steps};
use crate::packs::store::{
    self, ResourceAccessSpec, UpsertMachinePack, can_manage_resource, can_see_pack_scripts,
    can_see_profile_secrets_and_hidden_params, can_view_pack, can_view_pack_summary,
    can_view_profile, effective_mode_and_steps, prepare_pack_summary_for_caller,
    require_not_viewer, resolve_create_access, resolve_update_access, sanitize_pack_for_caller,
    sanitize_profile_for_caller,
};
use crate::packs::{os_label, pack_logs_zip, parse_os, sync_packs_dir};
use crate::services::machines::{
    AuditedJobSpec, audited_job, emit_machine, load_usable, load_visible, node_for_machine,
};
use crate::state::AppState;

/// Optional scope and visibility fields extracted from TOML import requests (`PackImportQuery` /
/// `ImportTomlRequest`).
#[derive(Debug, Clone, Default)]
pub struct ImportAccessOptions {
    pub scope: Option<ResourceScope>,
    pub visibility: Option<ResourceVisibility>,
    pub allowed_roles: Option<Vec<Role>>,
    pub allowed_group_ids: Option<Vec<Uuid>>,
    pub shared_user_ids: Option<Vec<Uuid>>,
}

/// Require an Operator or Admin human session (blocks Members, Viewers, and all Bearer tokens).
fn require_operator_or_admin_human(user: &CurrentUser, action: &str) -> LabResult<()> {
    user.require_human_session()?;
    if !user.0.role.is_operator_or_admin() {
        return Err(LabError::forbidden(
            format!("Only admins and operators can {action}"),
            None,
        ));
    }
    Ok(())
}

fn pack_access_spec(pack: &SoftwarePack) -> ResourceAccessSpec {
    ResourceAccessSpec {
        scope: pack.scope,
        owner_id: pack.owner_id,
        visibility: pack.visibility,
        allowed_roles: pack.allowed_roles.clone(),
        allowed_group_ids: pack.allowed_group_ids.clone(),
        shared_user_ids: pack.shared_user_ids.clone(),
    }
}

fn profile_access_spec(profile: &PackProfile) -> ResourceAccessSpec {
    ResourceAccessSpec {
        scope: profile.scope,
        owner_id: profile.owner_id,
        visibility: profile.visibility,
        allowed_roles: profile.allowed_roles.clone(),
        allowed_group_ids: profile.allowed_group_ids.clone(),
        shared_user_ids: profile.shared_user_ids.clone(),
    }
}

async fn require_visible_pack(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<SoftwarePack> {
    let pack = store::require_pack(&st.db, id).await?;
    if !can_view_pack(&pack, user) {
        return Err(LabError::not_found(format!("Software pack {id}")));
    }
    Ok(pack)
}

async fn require_visible_profile_with_pack(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<(PackProfile, SoftwarePack)> {
    let prof = store::require_profile(&st.db, id).await?;
    let pack = store::require_pack(&st.db, prof.pack_id).await?;
    if !can_view_pack(&pack, user) || !can_view_profile(&prof, user) {
        return Err(LabError::not_found(format!("Pack profile {id}")));
    }
    Ok((prof, pack))
}

async fn audit_pack(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    target_kind: &str,
    target_id: Uuid,
    detail: serde_json::Value,
) -> LabResult<()> {
    db::audit(
        &st.db,
        Some(&user.0),
        action,
        target_kind,
        Some(target_id.to_string()),
        user.audit_detail(detail),
    )
    .await
}

// ===========================================================================
// Software Packs CRUD + TOML import/export + GitOps sync
// ===========================================================================

pub async fn list_packs(st: &AppState, user: &CurrentUser) -> LabResult<Vec<SoftwarePackSummary>> {
    let summaries = store::list_pack_summaries(&st.db).await?;
    Ok(summaries
        .into_iter()
        .filter(|p| can_view_pack_summary(p, user))
        .map(|p| prepare_pack_summary_for_caller(p, user))
        .collect())
}

pub async fn get_pack(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<SoftwarePack> {
    let pack = require_visible_pack(st, user, id).await?;
    Ok(sanitize_pack_for_caller(pack, user))
}

fn validate_manifest_artifact_urls(manifest: &PackManifest, allow_private: bool) -> LabResult<()> {
    for (os_key, spec) in [
        ("windows", manifest.os.windows.as_ref()),
        ("linux", manifest.os.linux.as_ref()),
        ("mac_os", manifest.os.mac_os.as_ref()),
    ] {
        if let Some(url) = spec
            .and_then(|s| s.artifact.as_ref())
            .and_then(|a| a.default_url.as_deref())
        {
            crate::ssrf::validate_url_syntax(url, allow_private)
                .map_err(|e| e.on_field(&format!("os.{os_key}.artifact.default_url")))?;
        }
    }
    Ok(())
}

fn validate_profile_override_urls(
    overrides: &lab_core::PackOsOverrides,
    allow_private: bool,
) -> LabResult<()> {
    for (os_key, ov) in [
        ("windows", overrides.windows.as_ref()),
        ("linux", overrides.linux.as_ref()),
        ("mac_os", overrides.mac_os.as_ref()),
    ] {
        if let Some(url) = ov.and_then(|o| o.download_url.as_deref()) {
            crate::ssrf::validate_url_syntax(url, allow_private)
                .map_err(|e| e.on_field(&format!("os_overrides.{os_key}.download_url")))?;
        }
    }
    Ok(())
}

pub async fn create_pack(
    st: &AppState,
    user: &CurrentUser,
    req: &CreatePackRequest,
) -> LabResult<SoftwarePack> {
    let access = resolve_create_access(
        user,
        req.scope,
        req.visibility,
        req.allowed_roles.as_deref(),
        req.allowed_group_ids.as_deref(),
        req.shared_user_ids.as_deref(),
    )?;
    req.manifest.validate()?;
    validate_manifest_artifact_urls(&req.manifest, st.config.allow_private_downloads_enabled())?;
    let pack =
        store::insert_pack_with_access(&st.db, &req.manifest, PackSource::Ui, &access).await?;
    audit_pack(
        st,
        user,
        "pack.create",
        "software_pack",
        pack.id,
        serde_json::json!({
            "slug": pack.slug,
            "name": pack.name,
            "version": pack.version,
            "scope": pack.scope,
            "owner_id": pack.owner_id,
            "visibility": pack.visibility,
            "allowed_roles": pack.allowed_roles,
            "allowed_group_ids": pack.allowed_group_ids,
            "shared_user_ids": pack.shared_user_ids,
        }),
    )
    .await?;
    Ok(sanitize_pack_for_caller(pack, user))
}

pub async fn import_pack_toml(
    st: &AppState,
    user: &CurrentUser,
    raw_toml: &str,
    opts: &ImportAccessOptions,
) -> LabResult<SoftwarePack> {
    let access = resolve_create_access(
        user,
        opts.scope,
        opts.visibility,
        opts.allowed_roles.as_deref(),
        opts.allowed_group_ids.as_deref(),
        opts.shared_user_ids.as_deref(),
    )?;
    let manifest = PackManifest::from_toml(raw_toml)?;
    manifest.validate()?;
    validate_manifest_artifact_urls(&manifest, st.config.allow_private_downloads_enabled())?;
    let pack = if let Some(existing) =
        store::get_pack_by_slug_in_scope(&st.db, &manifest.slug, access.scope, access.owner_id)
            .await?
    {
        if existing.source == PackSource::Gitops {
            return Err(LabError::conflict(
                format!(
                    "Pack '{}' is managed via packs_dir (gitops) and is read-only",
                    existing.slug
                ),
                Some("Edit the .pack.toml file in packs_dir and run POST /api/packs/sync."),
            ));
        }
        if !can_manage_resource(existing.scope, existing.owner_id, user) {
            return Err(LabError::forbidden(
                format!(
                    "You do not have permission to update pack '{}'",
                    existing.slug
                ),
                None,
            ));
        }
        let existing_access = pack_access_spec(&existing);
        let merged = resolve_update_access(
            &existing_access,
            opts.visibility,
            opts.allowed_roles.as_deref(),
            opts.allowed_group_ids.as_deref(),
            opts.shared_user_ids.as_deref(),
        )?;
        store::update_pack_with_access(&st.db, existing.id, &manifest, &merged).await?
    } else {
        store::insert_pack_with_access(&st.db, &manifest, PackSource::Imported, &access).await?
    };
    audit_pack(
        st,
        user,
        "pack.import",
        "software_pack",
        pack.id,
        serde_json::json!({
            "slug": pack.slug,
            "name": pack.name,
            "version": pack.version,
            "scope": pack.scope,
            "owner_id": pack.owner_id,
            "visibility": pack.visibility,
            "allowed_roles": pack.allowed_roles,
            "allowed_group_ids": pack.allowed_group_ids,
            "shared_user_ids": pack.shared_user_ids,
        }),
    )
    .await?;
    Ok(sanitize_pack_for_caller(pack, user))
}

pub async fn export_pack_toml(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<(String, String)> {
    user.require_human_session()?;
    let pack = require_visible_pack(st, user, id).await?;
    if !can_see_pack_scripts(&pack, user) {
        return Err(LabError::forbidden(
            "You do not have permission to export this software pack",
            None,
        ));
    }
    let toml = pack.manifest.to_toml()?;
    Ok((format!("{}.pack.toml", pack.slug), toml))
}

pub async fn update_pack(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UpdatePackRequest,
) -> LabResult<SoftwarePack> {
    user.require_human_session()?;
    require_not_viewer(user, "update software packs")?;
    let existing = require_visible_pack(st, user, id).await?;
    if !can_manage_resource(existing.scope, existing.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to edit pack '{}'",
                existing.slug
            ),
            None,
        ));
    }
    let existing_access = pack_access_spec(&existing);
    let updated_access = resolve_update_access(
        &existing_access,
        req.visibility,
        req.allowed_roles.as_deref(),
        req.allowed_group_ids.as_deref(),
        req.shared_user_ids.as_deref(),
    )?;

    let edits_content = req.manifest.is_some()
        || req.name.is_some()
        || req.description.is_some()
        || req.version.is_some()
        || req.category.is_some();

    let updated = if existing.source == PackSource::Gitops {
        if edits_content {
            return Err(LabError::conflict(
                format!(
                    "Pack '{}' is managed via packs_dir (gitops) and its manifest is read-only",
                    existing.slug
                ),
                Some(
                    "Edit the .pack.toml file in packs_dir and run POST /api/packs/sync (visibility and sharing settings may still be updated via API).",
                ),
            ));
        }
        store::update_pack_access(&st.db, id, &updated_access).await?
    } else {
        let mut manifest = req.manifest.clone().unwrap_or(existing.manifest);
        if let Some(name) = &req.name {
            manifest.name.clone_from(name);
        }
        if let Some(desc) = &req.description {
            manifest.description.clone_from(desc);
        }
        if let Some(ver) = &req.version {
            manifest.version.clone_from(ver);
        }
        if let Some(cat) = &req.category {
            manifest.category.clone_from(cat);
        }
        manifest.validate()?;
        validate_manifest_artifact_urls(&manifest, st.config.allow_private_downloads_enabled())?;
        store::update_pack_with_access(&st.db, id, &manifest, &updated_access).await?
    };

    audit_pack(
        st,
        user,
        "pack.update",
        "software_pack",
        updated.id,
        serde_json::json!({
            "slug": updated.slug,
            "name": updated.name,
            "version": updated.version,
            "scope": updated.scope,
            "owner_id": updated.owner_id,
            "visibility": updated.visibility,
            "allowed_roles": updated.allowed_roles,
            "allowed_group_ids": updated.allowed_group_ids,
            "shared_user_ids": updated.shared_user_ids,
        }),
    )
    .await?;
    Ok(sanitize_pack_for_caller(updated, user))
}

pub async fn delete_pack(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<()> {
    user.require_human_session()?;
    require_not_viewer(user, "delete software packs")?;
    let existing = require_visible_pack(st, user, id).await?;
    if !can_manage_resource(existing.scope, existing.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to delete pack '{}'",
                existing.slug
            ),
            None,
        ));
    }
    if existing.source == PackSource::Gitops {
        return Err(LabError::conflict(
            format!(
                "Pack '{}' is managed via packs_dir (gitops) and cannot be deleted via API",
                existing.slug
            ),
            Some("Remove its .pack.toml file from packs_dir and run POST /api/packs/sync."),
        ));
    }
    let shas = store::delete_pack(&st.db, id).await?;
    for sha in shas {
        crate::api::artifacts::gc_pack_artifact_in_store(st, &sha).await;
    }
    audit_pack(
        st,
        user,
        "pack.delete",
        "software_pack",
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

pub async fn sync_packs(st: &AppState, user: &CurrentUser) -> LabResult<PackSyncResponse> {
    require_operator_or_admin_human(user, "sync GitOps packs")?;
    let Some(dir) = &st.config.packs_dir else {
        return Err(LabError::invalid(
            "packs_dir is not configured on this server",
            Some("Set packs_dir in labd.toml (or LABD_PACKS_DIR) to enable GitOps pack sync."),
        ));
    };
    let resp = sync_packs_dir(&st.db, dir).await?;
    db::audit(
        &st.db,
        Some(&user.0),
        "pack.sync",
        "software_pack",
        None,
        user.audit_detail(serde_json::json!({
            "synced_packs": resp.synced_packs,
            "synced_runbooks": resp.synced_runbooks,
            "removed_packs": resp.removed_packs,
            "removed_runbooks": resp.removed_runbooks,
        })),
    )
    .await?;
    Ok(resp)
}

// ===========================================================================
// Pack Artifacts (pack-level and profile-level)
// ===========================================================================

async fn replicate_pack_blob_to_r2(
    st: &AppState,
    sha256: &str,
    replaced_sha: Option<&str>,
) -> LabResult<()> {
    if st.artifacts.backend() != crate::config::ArtifactBackend::R2 {
        return Ok(());
    }
    let key = crate::artifacts::pack_key(sha256)?;
    let local_path = crate::packs::artifact_blob_path(&st.config.data_dir, sha256);
    st.artifacts.put_local_file(&key, &local_path).await?;
    let _ = tokio::fs::remove_file(&local_path).await;
    if let Some(prev) = replaced_sha
        && prev != sha256
    {
        crate::api::artifacts::gc_pack_artifact_in_store(st, prev).await;
    }
    Ok(())
}

pub async fn upload_pack_artifact(
    st: &AppState,
    user: &CurrentUser,
    pack_id: Uuid,
    os_raw: &str,
    file_name: &str,
    body: Body,
) -> LabResult<PackArtifactInfo> {
    user.require_human_session()?;
    require_not_viewer(user, "upload pack artifacts")?;
    let os = parse_os(os_raw)?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    if !can_manage_resource(pack.scope, pack.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to upload artifacts for pack '{}'",
                pack.slug
            ),
            None,
        ));
    }
    let spec = pack
        .manifest
        .os
        .get(os)
        .and_then(|s| s.artifact.clone())
        .unwrap_or_default();
    let prev_sha = store::get_pack_artifact(&st.db, pack_id, os)
        .await?
        .map(|a| a.sha256);
    let info = upload_artifact(
        &st.db,
        &st.config.data_dir,
        pack_id,
        None,
        os,
        file_name,
        &spec,
        body,
    )
    .await?;
    replicate_pack_blob_to_r2(st, &info.sha256, prev_sha.as_deref()).await?;
    audit_pack(
        st,
        user,
        "pack.artifact_upload",
        "software_pack",
        pack_id,
        serde_json::json!({
            "os": os_raw,
            "file_name": info.file_name,
            "sha256": info.sha256,
            "size_bytes": info.size_bytes,
        }),
    )
    .await?;
    Ok(info)
}

pub async fn download_pack_artifact(
    st: &AppState,
    user: &CurrentUser,
    pack_id: Uuid,
    os_raw: &str,
    override_url: Option<&str>,
) -> LabResult<PackArtifactInfo> {
    user.require_human_session()?;
    require_not_viewer(user, "download pack artifacts")?;
    let os = parse_os(os_raw)?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    if !can_manage_resource(pack.scope, pack.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to download artifacts for pack '{}'",
                pack.slug
            ),
            None,
        ));
    }
    let spec = pack
        .manifest
        .os
        .get(os)
        .and_then(|s| s.artifact.clone())
        .unwrap_or_default();
    let url = override_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(spec.default_url.as_deref())
        .ok_or_else(|| {
            LabError::invalid(
                format!(
                    "pack '{}' has no download URL configured for {}",
                    pack.slug,
                    os_label(os)
                ),
                Some("Provide a URL in the request body or set default_url in the manifest."),
            )
        })?;
    let prev_sha = store::get_pack_artifact(&st.db, pack_id, os)
        .await?
        .map(|a| a.sha256);
    let info = download_artifact(
        &st.db,
        &st.config.data_dir,
        pack_id,
        None,
        os,
        url,
        &spec,
        st.config.allow_private_downloads_enabled(),
    )
    .await?;
    replicate_pack_blob_to_r2(st, &info.sha256, prev_sha.as_deref()).await?;
    audit_pack(
        st,
        user,
        "pack.artifact_download",
        "software_pack",
        pack_id,
        serde_json::json!({
            "os": os_raw,
            "file_name": info.file_name,
            "sha256": info.sha256,
            "size_bytes": info.size_bytes,
            "url": url,
        }),
    )
    .await?;
    Ok(info)
}

// ===========================================================================
// Pack Profiles + Audited Secret Reveal + Profile Artifacts
// ===========================================================================

fn validate_profile_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err(
            LabError::invalid("profile name must be 1 to 80 printable characters", None)
                .on_field("name"),
        );
    }
    Ok(name.to_owned())
}

pub async fn list_profiles(
    st: &AppState,
    user: &CurrentUser,
    pack_id: Option<Uuid>,
) -> LabResult<Vec<PackProfile>> {
    let profiles = store::list_profiles(&st.db, pack_id).await?;
    let mut pack_cache: std::collections::HashMap<Uuid, Option<SoftwarePack>> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(profiles.len());
    for prof in profiles {
        if let std::collections::hash_map::Entry::Vacant(e) = pack_cache.entry(prof.pack_id) {
            let p = store::get_pack(&st.db, prof.pack_id).await?;
            e.insert(p);
        }
        let Some(Some(pack)) = pack_cache.get(&prof.pack_id) else {
            continue;
        };
        if !can_view_pack(pack, user) || !can_view_profile(&prof, user) {
            continue;
        }
        out.push(sanitize_profile_for_caller(prof, &pack.manifest, user));
    }
    Ok(out)
}

pub async fn get_profile(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<PackProfile> {
    let (prof, pack) = require_visible_profile_with_pack(st, user, id).await?;
    Ok(sanitize_profile_for_caller(prof, &pack.manifest, user))
}

pub async fn create_profile(
    st: &AppState,
    user: &CurrentUser,
    req: &CreatePackProfileRequest,
) -> LabResult<PackProfile> {
    let access = resolve_create_access(
        user,
        req.scope,
        req.visibility,
        req.allowed_roles.as_deref(),
        req.allowed_group_ids.as_deref(),
        req.shared_user_ids.as_deref(),
    )?;
    let name = validate_profile_name(&req.name)?;
    let pack = require_visible_pack(st, user, req.pack_id).await?;
    if pack.scope == ResourceScope::User && access.scope == ResourceScope::Global {
        return Err(LabError::invalid(
            "cannot create a global profile on a user-scoped pack",
            Some("Set scope to 'user' when creating a profile for a personal pack."),
        )
        .on_field("scope"));
    }
    validate_os_overrides(&req.os_overrides)?;
    validate_profile_override_urls(
        &req.os_overrides,
        st.config.allow_private_downloads_enabled(),
    )?;
    validate_bound_params(
        &pack.manifest.params,
        &req.params,
        &BTreeSet::new(),
        &req.secrets,
        None,
        true,
    )?;
    let profile = store::insert_profile_with_access(
        &st.db,
        &st.secrets,
        req.pack_id,
        &name,
        &req.params,
        &req.secrets,
        &req.help_overrides,
        &req.os_overrides,
        &access,
    )
    .await?;
    audit_pack(
        st,
        user,
        "pack_profile.create",
        "pack_profile",
        profile.id,
        serde_json::json!({
            "name": profile.name,
            "pack_id": profile.pack_id,
            "pack_slug": profile.pack_slug,
            "secret_keys_set": profile.secret_keys_set,
            "scope": profile.scope,
            "owner_id": profile.owner_id,
            "visibility": profile.visibility,
            "allowed_roles": profile.allowed_roles,
            "allowed_group_ids": profile.allowed_group_ids,
            "shared_user_ids": profile.shared_user_ids,
        }),
    )
    .await?;
    Ok(sanitize_profile_for_caller(profile, &pack.manifest, user))
}

pub async fn update_profile(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UpdatePackProfileRequest,
) -> LabResult<PackProfile> {
    user.require_human_session()?;
    require_not_viewer(user, "update pack profiles")?;
    let (existing, pack) = require_visible_profile_with_pack(st, user, id).await?;
    if !can_manage_resource(existing.scope, existing.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to edit profile '{}'",
                existing.name
            ),
            None,
        ));
    }
    let touches_secrets = req.secrets.is_some() || !req.clear_secrets.is_empty();
    if touches_secrets && !can_see_profile_secrets_and_hidden_params(&existing, user) {
        return Err(LabError::forbidden(
            "Only the profile owner may modify secrets on a personal profile",
            None,
        ));
    }
    let existing_access = profile_access_spec(&existing);
    let updated_access = resolve_update_access(
        &existing_access,
        req.visibility,
        req.allowed_roles.as_deref(),
        req.allowed_group_ids.as_deref(),
        req.shared_user_ids.as_deref(),
    )?;

    let name = match &req.name {
        Some(n) => validate_profile_name(n)?,
        None => existing.name.clone(),
    };
    let params = req.params.clone().unwrap_or(existing.params);
    let help_overrides = req
        .help_overrides
        .clone()
        .unwrap_or(existing.help_overrides);
    let os_overrides = req.os_overrides.clone().unwrap_or(existing.os_overrides);
    validate_os_overrides(&os_overrides)?;
    validate_profile_override_urls(&os_overrides, st.config.allow_private_downloads_enabled())?;

    // Effective set of present secrets after applying clear_secrets and req.secrets.
    let mut present_secrets: BTreeSet<String> = existing.secret_keys_set.into_iter().collect();
    for k in &req.clear_secrets {
        present_secrets.remove(k);
    }
    let empty_secrets = BTreeMap::new();
    let new_secrets = req.secrets.as_ref().unwrap_or(&empty_secrets);
    for (k, v) in new_secrets {
        if v.is_empty() {
            present_secrets.remove(k);
        }
    }

    validate_bound_params(
        &pack.manifest.params,
        &params,
        &present_secrets,
        new_secrets,
        None,
        true,
    )?;

    let updated = store::update_profile_with_access(
        &st.db,
        &st.secrets,
        id,
        &name,
        &params,
        req.secrets.as_ref(),
        &req.clear_secrets,
        &help_overrides,
        &os_overrides,
        &updated_access,
    )
    .await?;
    audit_pack(
        st,
        user,
        "pack_profile.update",
        "pack_profile",
        updated.id,
        serde_json::json!({
            "name": updated.name,
            "pack_id": updated.pack_id,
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
    Ok(sanitize_profile_for_caller(updated, &pack.manifest, user))
}

pub async fn delete_profile(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<()> {
    user.require_human_session()?;
    require_not_viewer(user, "delete pack profiles")?;
    let (existing, _pack) = require_visible_profile_with_pack(st, user, id).await?;
    if !can_manage_resource(existing.scope, existing.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to delete profile '{}'",
                existing.name
            ),
            None,
        ));
    }
    let shas = store::delete_profile(&st.db, id).await?;
    for sha in shas {
        crate::api::artifacts::gc_pack_artifact_in_store(st, &sha).await;
    }
    audit_pack(
        st,
        user,
        "pack_profile.delete",
        "pack_profile",
        id,
        serde_json::json!({
            "name": existing.name,
            "pack_slug": existing.pack_slug,
            "scope": existing.scope,
            "owner_id": existing.owner_id,
        }),
    )
    .await
}

/// Human session only: reveal one sealed secret on a profile (audit-logged).
///
/// Global profiles require Admin or Operator; personal user profiles require the owning user.
pub async fn reveal_profile_secret(
    st: &AppState,
    user: &CurrentUser,
    profile_id: Uuid,
    param_key: &str,
) -> LabResult<RevealPackSecretResponse> {
    user.require_human_session()?;
    let (profile, _pack) = require_visible_profile_with_pack(st, user, profile_id).await?;
    if !can_see_profile_secrets_and_hidden_params(&profile, user) {
        return Err(LabError::forbidden(
            "You do not have permission to reveal secrets on this pack profile",
            None,
        ));
    }
    let value = store::open_profile_secret(&st.db, &st.secrets, profile_id, param_key).await?;
    audit_pack(
        st,
        user,
        "pack_profile.reveal_secret",
        "pack_profile",
        profile_id,
        serde_json::json!({
            "profile_name": profile.name,
            "pack_slug": profile.pack_slug,
            "param_key": param_key,
            "scope": profile.scope,
            "owner_id": profile.owner_id,
        }),
    )
    .await?;
    Ok(RevealPackSecretResponse {
        param_key: param_key.to_owned(),
        value,
    })
}

pub async fn upload_profile_artifact(
    st: &AppState,
    user: &CurrentUser,
    profile_id: Uuid,
    os_raw: &str,
    file_name: &str,
    body: Body,
) -> LabResult<PackArtifactInfo> {
    user.require_human_session()?;
    require_not_viewer(user, "upload profile artifacts")?;
    let os = parse_os(os_raw)?;
    let (profile, pack) = require_visible_profile_with_pack(st, user, profile_id).await?;
    if !can_manage_resource(profile.scope, profile.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to upload artifacts for profile '{}'",
                profile.name
            ),
            None,
        ));
    }
    let spec = pack
        .manifest
        .os
        .get(os)
        .and_then(|s| s.artifact.clone())
        .unwrap_or_default();
    let prev_sha = store::get_profile_artifact(&st.db, profile_id, os)
        .await?
        .map(|a| a.sha256);
    let info = upload_artifact(
        &st.db,
        &st.config.data_dir,
        pack.id,
        Some(profile_id),
        os,
        file_name,
        &spec,
        body,
    )
    .await?;
    replicate_pack_blob_to_r2(st, &info.sha256, prev_sha.as_deref()).await?;
    audit_pack(
        st,
        user,
        "pack_profile.artifact_upload",
        "pack_profile",
        profile_id,
        serde_json::json!({
            "os": os_raw,
            "file_name": info.file_name,
            "sha256": info.sha256,
            "size_bytes": info.size_bytes,
        }),
    )
    .await?;
    Ok(info)
}

pub async fn download_profile_artifact(
    st: &AppState,
    user: &CurrentUser,
    profile_id: Uuid,
    os_raw: &str,
    override_url: Option<&str>,
) -> LabResult<PackArtifactInfo> {
    user.require_human_session()?;
    require_not_viewer(user, "download profile artifacts")?;
    let os = parse_os(os_raw)?;
    let (profile, pack) = require_visible_profile_with_pack(st, user, profile_id).await?;
    if !can_manage_resource(profile.scope, profile.owner_id, user) {
        return Err(LabError::forbidden(
            format!(
                "You do not have permission to download artifacts for profile '{}'",
                profile.name
            ),
            None,
        ));
    }
    let spec = pack
        .manifest
        .os
        .get(os)
        .and_then(|s| s.artifact.clone())
        .unwrap_or_default();
    let prof_url = profile
        .os_overrides
        .get(os)
        .and_then(|o| o.download_url.as_deref());
    let url = override_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(prof_url)
        .or(spec.default_url.as_deref())
        .ok_or_else(|| {
            LabError::invalid(
                format!(
                    "profile '{}' has no download URL configured for {}",
                    profile.name,
                    os_label(os)
                ),
                Some("Set download_url on the profile or default_url on the pack."),
            )
        })?;
    let prev_sha = store::get_profile_artifact(&st.db, profile_id, os)
        .await?
        .map(|a| a.sha256);
    let info = download_artifact(
        &st.db,
        &st.config.data_dir,
        pack.id,
        Some(profile_id),
        os,
        url,
        &spec,
        st.config.allow_private_downloads_enabled(),
    )
    .await?;
    replicate_pack_blob_to_r2(st, &info.sha256, prev_sha.as_deref()).await?;
    audit_pack(
        st,
        user,
        "pack_profile.artifact_download",
        "pack_profile",
        profile_id,
        serde_json::json!({
            "os": os_raw,
            "file_name": info.file_name,
            "sha256": info.sha256,
            "size_bytes": info.size_bytes,
            "url": url,
        }),
    )
    .await?;
    Ok(info)
}

// ===========================================================================
// Machine Create upfront validation (`CreateMachineRequest.packs`)
// ===========================================================================

/// Validated pack selection attached to `CheckedCreate`.
#[derive(Clone)]
pub struct ValidatedCreatePack {
    pub pack: SoftwarePack,
    pub profile: Option<PackProfile>,
    pub options: BTreeMap<String, serde_json::Value>,
    pub mode: PackMode,
}

/// Validate `CreateMachineRequest.packs` upfront before queueing machine creation (§9.6).
pub async fn check_create_packs(
    st: &AppState,
    os: OsFamily,
    specs: &[MachinePackInstallSpec],
) -> LabResult<Vec<ValidatedCreatePack>> {
    check_create_packs_inner(st, None, os, specs).await
}

/// Validate `CreateMachineRequest.packs` upfront while enforcing caller visibility on every
/// requested pack and profile.
pub async fn check_create_packs_for_user(
    st: &AppState,
    user: &CurrentUser,
    os: OsFamily,
    specs: &[MachinePackInstallSpec],
) -> LabResult<Vec<ValidatedCreatePack>> {
    require_not_viewer(user, "install packs on machines")?;
    check_create_packs_inner(st, Some(user), os, specs).await
}

async fn check_create_packs_inner(
    st: &AppState,
    user: Option<&CurrentUser>,
    os: OsFamily,
    specs: &[MachinePackInstallSpec],
) -> LabResult<Vec<ValidatedCreatePack>> {
    let mut seen = HashSet::with_capacity(specs.len());
    let mut validated = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.iter().enumerate() {
        if !seen.insert(spec.pack_id) {
            return Err(LabError::invalid(
                format!("duplicate pack_id '{}' in packs list", spec.pack_id),
                None,
            )
            .on_field(&format!("packs[{idx}].pack_id")));
        }
        let pack = match user {
            Some(u) => require_visible_pack(st, u, spec.pack_id).await?,
            None => store::require_pack(&st.db, spec.pack_id).await?,
        };
        let profile = match spec.profile_id {
            Some(pid) => {
                let p = store::require_profile(&st.db, pid).await?;
                if let Some(u) = user
                    && !can_view_profile(&p, u)
                {
                    return Err(LabError::not_found(format!("Pack profile {pid}")));
                }
                if p.pack_id != pack.id {
                    return Err(LabError::invalid(
                        format!(
                            "profile '{}' belongs to pack '{}', not '{}'",
                            p.name, p.pack_slug, pack.slug
                        ),
                        None,
                    )
                    .on_field(&format!("packs[{idx}].profile_id")));
                }
                Some(p)
            }
            None => None,
        };
        // Validate required parameters are satisfied (either via profile or manifest defaults).
        let _ = resolve_pack_params(st, &pack, profile.as_ref(), os, true).await?;

        let has_artifact = crate::packs::artifacts::has_cached_artifact_in_store(
            &st.db,
            &st.config.data_dir,
            st.artifacts.as_ref(),
            pack.id,
            profile.as_ref(),
            os,
        )
        .await?;

        let mode = validate_pack_ready_for_create(
            &pack,
            profile.as_ref(),
            os,
            &spec.options,
            has_artifact,
        )?;
        validated.push(ValidatedCreatePack {
            pack,
            profile,
            options: spec.options.clone(),
            mode,
        });
    }
    Ok(validated)
}

// ===========================================================================
// Per-machine pack operations (usable machines only; `lab:packs`)
// ===========================================================================

pub async fn list_machine_packs(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
) -> LabResult<Vec<MachinePackDetail>> {
    let m = load_visible(st, user, machine_id).await?;
    user.check_machine_prefix(&m)?;
    store::list_machine_packs(&st.db, machine_id).await
}

fn require_running(m: &lab_core::Machine) -> LabResult<()> {
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            format!("{} is not running", m.name),
            Some("Start the machine first, then try again."),
        ));
    }
    Ok(())
}

/// Enforce ADR-0003 instance ownership: reject pack/runbook guest operations on imported VMs.
pub(crate) fn require_managed(m: &lab_core::Machine, action: &str) -> LabResult<()> {
    if m.imported {
        return Err(LabError::forbidden(
            format!(
                "{} is an imported machine, so {action} is not allowed",
                m.name
            ),
            Some("Only Testlab-created machines support Software Packs and Runbooks."),
        ));
    }
    Ok(())
}

/// Reject pack/runbook mutations while the machine is paused by a pending `HITL` gate or
/// active out-of-band verifier lock.
pub(crate) async fn require_hitl_unpaused(st: &AppState, machine_id: Uuid) -> LabResult<()> {
    if st
        .hitl
        .is_paused_checked(&st.db, machine_id)
        .await?
        .is_some()
    {
        st.hitl.require_unpaused(machine_id)?;
    }
    Ok(())
}

pub async fn start_install_pack(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
    req: &InstallPackRequest,
) -> LabResult<Job> {
    require_not_viewer(user, "install packs")?;
    let m = load_usable(st, user, machine_id).await?;
    require_managed(&m, "installing packs")?;
    require_running(&m)?;
    require_hitl_unpaused(st, m.id).await?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    let profile = match req.profile_id {
        Some(pid) => {
            let p = store::require_profile(&st.db, pid).await?;
            if !can_view_profile(&p, user) {
                return Err(LabError::not_found(format!("Pack profile {pid}")));
            }
            if p.pack_id != pack.id {
                return Err(LabError::invalid(
                    format!(
                        "profile '{}' belongs to pack '{}', not '{}'",
                        p.name, p.pack_slug, pack.slug
                    ),
                    None,
                )
                .on_field("profile_id"));
            }
            Some(p)
        }
        None => None,
    };

    // Upfront validation before queueing.
    let _ = resolve_pack_params(st, &pack, profile.as_ref(), m.os, true).await?;
    let has_art = crate::packs::artifacts::has_cached_artifact_in_store(
        &st.db,
        &st.config.data_dir,
        st.artifacts.as_ref(),
        pack.id,
        profile.as_ref(),
        m.os,
    )
    .await?;
    let mode =
        validate_pack_ready_for_create(&pack, profile.as_ref(), m.os, &req.options, has_art)?;
    if mode != PackMode::Automatic {
        return Err(LabError::invalid(
            format!(
                "pack '{}' uses '{mode:?}' mode on {}; use guided-step / guided-complete instead",
                pack.slug,
                os_label(m.os)
            ),
            None,
        ));
    }

    let provider = node_for_machine(st, &m).await?.provider();
    let st2 = st.clone();
    let m2 = m.clone();
    let pack2 = pack.clone();
    let profile2 = profile.clone();
    let opts2 = req.options.clone();
    let by = user.0.clone();
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::InstallPack,
            machine: &m,
            message: format!("Waiting to install {} on {}", pack.name, m.name),
            steps: install_steps(true),
            action: "pack.install",
            detail: serde_json::json!({
                "pack_id": pack.id,
                "pack_slug": pack.slug,
                "profile_id": profile.as_ref().map(|p| p.id),
            }),
        },
        move |ctx| async move {
            let msg = install_pack(
                &st2,
                &ctx,
                InstallPackJob {
                    provider: &provider,
                    machine: &m2,
                    pack: &pack2,
                    profile: profile2.as_ref(),
                    options: &opts2,
                    by: &by,
                    take_snapshot: true,
                    step_base: 0,
                    health_poll_interval: None,
                },
            )
            .await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

pub async fn start_uninstall_pack(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
) -> LabResult<Job> {
    require_not_viewer(user, "uninstall packs")?;
    let m = load_usable(st, user, machine_id).await?;
    require_managed(&m, "uninstalling packs")?;
    require_running(&m)?;
    require_hitl_unpaused(st, m.id).await?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    if pack
        .manifest
        .os
        .get(m.os)
        .and_then(|s| s.uninstall.as_ref())
        .is_none()
    {
        return Err(LabError::invalid(
            format!(
                "pack '{}' has no uninstall script for {}",
                pack.slug,
                os_label(m.os)
            ),
            None,
        ));
    }
    let provider = node_for_machine(st, &m).await?.provider();
    let (st2, m2, pack2) = (st.clone(), m.clone(), pack.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::UninstallPack,
            machine: &m,
            message: format!("Waiting to uninstall {} on {}", pack.name, m.name),
            steps: vec![],
            action: "pack.uninstall",
            detail: serde_json::json!({ "pack_id": pack.id, "pack_slug": pack.slug }),
        },
        move |ctx| async move {
            let msg = uninstall_pack(&st2, &ctx, &provider, &m2, &pack2).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

pub async fn start_check_pack(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
) -> LabResult<Job> {
    require_not_viewer(user, "run pack health checks")?;
    let m = load_usable(st, user, machine_id).await?;
    require_managed(&m, "checking pack health")?;
    require_running(&m)?;
    require_hitl_unpaused(st, m.id).await?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    if pack
        .manifest
        .os
        .get(m.os)
        .and_then(|s| s.health_check.as_ref())
        .is_none()
    {
        return Err(LabError::invalid(
            format!(
                "pack '{}' has no health_check script for {}",
                pack.slug,
                os_label(m.os)
            ),
            None,
        ));
    }
    let provider = node_for_machine(st, &m).await?.provider();
    let (st2, m2, pack2) = (st.clone(), m.clone(), pack.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::CheckPackHealth,
            machine: &m,
            message: format!("Waiting to check {} on {}", pack.name, m.name),
            steps: vec![],
            action: "pack.check",
            detail: serde_json::json!({ "pack_id": pack.id, "pack_slug": pack.slug }),
        },
        move |ctx| async move {
            let msg = check_pack_health(&st2, &ctx, &provider, &m2, &pack2).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

pub async fn start_collect_pack_logs(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
) -> LabResult<Job> {
    require_not_viewer(user, "collect pack logs")?;
    let m = load_usable(st, user, machine_id).await?;
    require_managed(&m, "collecting pack logs")?;
    require_running(&m)?;
    require_hitl_unpaused(st, m.id).await?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    let provider = node_for_machine(st, &m).await?.provider();
    let existing = store::get_machine_pack(&st.db, machine_id, pack_id).await?;
    let (params, options_env) = match &existing {
        Some(mp) => resolve_env_for_existing(st, &pack, mp).await,
        None => (BTreeMap::new(), BTreeMap::new()),
    };
    let (st2, m2, pack2) = (st.clone(), m.clone(), pack.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::CollectPackLogs,
            machine: &m,
            message: format!("Waiting to collect {} logs on {}", pack.name, m.name),
            steps: log_steps(),
            action: "pack.logs",
            detail: serde_json::json!({ "pack_id": pack.id, "pack_slug": pack.slug }),
        },
        move |ctx| async move {
            let msg = collect_pack_logs(&st2, &ctx, &provider, &m2, &pack2, &params, &options_env)
                .await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

pub async fn open_pack_logs_zip(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
    job_id: Uuid,
) -> LabResult<(File, u64, String)> {
    let m = load_visible(st, user, machine_id).await?;
    user.check_machine_prefix(&m)?;
    let pack = store::require_pack(&st.db, pack_id).await?;
    let path = pack_logs_zip(&st.config.data_dir, machine_id, pack_id, job_id);
    let file = File::open(&path)
        .await
        .map_err(|_| LabError::not_found(format!("Collected logs for job {job_id}")))?;
    let len = file.metadata().await.map_err(internal)?.len();
    let name = format!("{}-{}-logs.zip", m.name, pack.slug);
    Ok((file, len, name))
}

pub async fn start_pack_action(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
    action_slug: &str,
    req: &RunPackActionRequest,
) -> LabResult<Job> {
    require_not_viewer(user, "run pack actions")?;
    let m = load_usable(st, user, machine_id).await?;
    require_managed(&m, "running pack actions")?;
    require_running(&m)?;
    require_hitl_unpaused(st, m.id).await?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    let action = pack
        .manifest
        .actions
        .iter()
        .find(|a| a.slug == action_slug)
        .ok_or_else(|| {
            LabError::not_found(format!("Action '{action_slug}' on pack '{}'", pack.slug))
        })?
        .clone();
    if action.os.get(m.os).is_none() {
        return Err(LabError::invalid(
            format!(
                "action '{}' is not supported on {}",
                action.slug,
                os_label(m.os)
            ),
            None,
        ));
    }
    if action.requires_installed {
        let existing = store::get_machine_pack(&st.db, machine_id, pack_id).await?;
        if !existing
            .as_ref()
            .is_some_and(|e| matches!(e.state, HealthState::Installed | HealthState::Degraded))
        {
            return Err(LabError::conflict(
                format!(
                    "Pack '{}' must be installed on {} to run '{}'",
                    pack.name, m.name, action.label
                ),
                Some("Install the pack first."),
            ));
        }
    }
    validate_bound_params(
        &action.params,
        &req.params,
        &BTreeSet::new(),
        &BTreeMap::new(),
        Some(m.os),
        true,
    )?;

    let provider = node_for_machine(st, &m).await?.provider();
    let (st2, m2, pack2, slug2, params2) = (
        st.clone(),
        m.clone(),
        pack.clone(),
        action.slug.clone(),
        req.params.clone(),
    );
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::RunPackAction,
            machine: &m,
            message: format!("Waiting to run '{}' on {}", action.label, m.name),
            steps: vec![],
            action: "pack.action",
            detail: serde_json::json!({
                "pack_id": pack.id,
                "pack_slug": pack.slug,
                "action_slug": action.slug,
            }),
        },
        move |ctx| async move {
            let msg = run_pack_action(&st2, &ctx, &provider, &m2, &pack2, &slug2, &params2).await?;
            ctx.update(msg, Some(1.0)).await
        },
    )
    .await
}

// ===========================================================================
// Guided Checklists (`guided-step`, `guided-complete`)
// ===========================================================================

pub async fn guided_step(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
    req: &GuidedStepTickRequest,
) -> LabResult<MachinePackDetail> {
    require_not_viewer(user, "update guided pack steps")?;
    let m = load_usable(st, user, machine_id).await?;
    require_managed(&m, "updating guided pack steps")?;
    require_hitl_unpaused(st, m.id).await?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    let profile = match req.profile_id {
        Some(pid) => {
            let p = store::require_profile(&st.db, pid).await?;
            if !can_view_profile(&p, user) {
                return Err(LabError::not_found(format!("Pack profile {pid}")));
            }
            if p.pack_id != pack.id {
                return Err(LabError::invalid(
                    format!(
                        "profile '{}' does not belong to pack '{}'",
                        p.name, pack.slug
                    ),
                    None,
                )
                .on_field("profile_id"));
            }
            Some(p)
        }
        None => None,
    };

    let (mode, steps) = effective_mode_and_steps(
        &pack.manifest,
        profile.as_ref().map(|p| &p.os_overrides),
        m.os,
    );
    if mode != PackMode::Guided || steps.is_empty() {
        return Err(LabError::invalid(
            format!(
                "pack '{}' does not use guided steps on {}",
                pack.slug,
                os_label(m.os)
            ),
            None,
        ));
    }
    if req.step_index as usize >= steps.len() {
        return Err(LabError::invalid(
            format!(
                "step_index {} out of range (pack has {} guided steps)",
                req.step_index,
                steps.len()
            ),
            None,
        )
        .on_field("step_index"));
    }

    let existing = store::get_machine_pack(&st.db, machine_id, pack_id).await?;
    let switching_profile = existing
        .as_ref()
        .is_some_and(|e| e.profile_id != req.profile_id);

    // Ensure parent machine_packs row exists before inserting into machine_pack_steps (FK).
    if existing.is_none() || switching_profile {
        store::upsert_machine_pack(
            &st.db,
            &UpsertMachinePack {
                machine_id,
                pack_id,
                profile_id: req.profile_id,
                state: HealthState::NotInstalled,
                healthy: false,
                deferred_start: false,
                version: None,
                summary: None,
                health: None,
                options: BTreeMap::new(),
                installed_at: None,
                checked_at: None,
            },
        )
        .await?;
        if switching_profile {
            store::clear_guided_steps(&st.db, machine_id, pack_id).await?;
        }
    }

    store::set_guided_step(
        &st.db,
        machine_id,
        pack_id,
        req.step_index,
        user.0.id,
        req.done,
    )
    .await?;

    let done_count = store::count_guided_steps_done(&st.db, machine_id, pack_id).await?;
    let all_done = done_count >= steps.len();
    let new_state = if all_done {
        HealthState::Installed
    } else {
        HealthState::NotInstalled
    };
    let now = db::now();
    store::upsert_machine_pack(
        &st.db,
        &UpsertMachinePack {
            machine_id,
            pack_id,
            profile_id: req.profile_id,
            state: new_state,
            healthy: all_done,
            deferred_start: false,
            version: None,
            summary: Some(if all_done {
                format!("Completed all {} guided step(s).", steps.len())
            } else {
                format!("{done_count} of {} guided step(s) complete.", steps.len())
            }),
            health: None,
            options: BTreeMap::new(),
            installed_at: all_done.then_some(now),
            checked_at: Some(now),
        },
    )
    .await?;

    if all_done {
        audit_pack(
            st,
            user,
            "pack.guided_complete",
            "machine",
            machine_id,
            serde_json::json!({
                "machine": m.name,
                "pack_id": pack.id,
                "pack_slug": pack.slug,
                "profile_id": req.profile_id,
            }),
        )
        .await?;
    } else {
        audit_pack(
            st,
            user,
            "pack.guided_step",
            "machine",
            machine_id,
            serde_json::json!({
                "machine": m.name,
                "pack_id": pack.id,
                "pack_slug": pack.slug,
                "step_index": req.step_index,
                "done": req.done,
            }),
        )
        .await?;
    }
    let _ = emit_machine(st, machine_id).await;
    store::get_machine_pack(&st.db, machine_id, pack_id)
        .await?
        .ok_or_else(|| LabError::not_found("Machine pack state"))
}

pub async fn guided_complete(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    pack_id: Uuid,
    req: &GuidedPackCompleteRequest,
) -> LabResult<MachinePackDetail> {
    require_not_viewer(user, "complete guided packs")?;
    let m = load_usable(st, user, machine_id).await?;
    require_managed(&m, "completing guided packs")?;
    require_hitl_unpaused(st, m.id).await?;
    let pack = require_visible_pack(st, user, pack_id).await?;
    let profile = match req.profile_id {
        Some(pid) => {
            let p = store::require_profile(&st.db, pid).await?;
            if !can_view_profile(&p, user) {
                return Err(LabError::not_found(format!("Pack profile {pid}")));
            }
            if p.pack_id != pack.id {
                return Err(LabError::invalid(
                    format!(
                        "profile '{}' does not belong to pack '{}'",
                        p.name, pack.slug
                    ),
                    None,
                )
                .on_field("profile_id"));
            }
            Some(p)
        }
        None => None,
    };

    let (mode, steps) = effective_mode_and_steps(
        &pack.manifest,
        profile.as_ref().map(|p| &p.os_overrides),
        m.os,
    );
    if mode != PackMode::Guided || steps.is_empty() {
        return Err(LabError::invalid(
            format!(
                "pack '{}' does not use guided steps on {}",
                pack.slug,
                os_label(m.os)
            ),
            None,
        ));
    }

    let now = db::now();
    store::upsert_machine_pack(
        &st.db,
        &UpsertMachinePack {
            machine_id,
            pack_id,
            profile_id: req.profile_id,
            state: HealthState::Installed,
            healthy: true,
            deferred_start: false,
            version: None,
            summary: Some(format!("Completed all {} guided step(s).", steps.len())),
            health: None,
            options: BTreeMap::new(),
            installed_at: Some(now),
            checked_at: Some(now),
        },
    )
    .await?;
    store::clear_guided_steps(&st.db, machine_id, pack_id).await?;
    for idx in 0..steps.len() {
        store::set_guided_step(&st.db, machine_id, pack_id, idx as u32, user.0.id, true).await?;
    }

    audit_pack(
        st,
        user,
        "pack.guided_complete",
        "machine",
        machine_id,
        serde_json::json!({
            "machine": m.name,
            "pack_id": pack.id,
            "pack_slug": pack.slug,
            "profile_id": req.profile_id,
        }),
    )
    .await?;
    let _ = emit_machine(st, machine_id).await;
    store::get_machine_pack(&st.db, machine_id, pack_id)
        .await?
        .ok_or_else(|| LabError::not_found("Machine pack state"))
}
