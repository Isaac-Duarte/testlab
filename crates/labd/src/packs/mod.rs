//! Generic Software Packs & Runbook Scripts engine (ADR-0008).
//!
//! Layered strictly above `Arc<dyn lab_core::Provider>` with zero hypervisor coupling.
//! All vendor-specific installation, health probing, generalization, and diagnostic
//! collection logic lives in portable `.pack.toml` / `.runbook.toml` manifests.

pub mod artifacts;
pub mod health;
pub mod jobs;
pub mod logs;
pub mod runner;
pub mod scrub;
pub mod store;
pub mod verify;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use lab_core::{LabError, LabResult, OsFamily, PackManifest, PackSyncResponse, RunbookManifest};
use uuid::Uuid;

use crate::config::Config;
use crate::db::Db;
use crate::error::internal;

/// Root directory under `data_dir` for all software pack artifacts, logs, and runbook bundles.
pub fn packs_root(data_dir: &Path) -> PathBuf {
    data_dir.join("packs")
}

/// Content-addressed pack artifact blob path: `<data_dir>/packs/artifacts/sha256/<hex>`.
pub fn artifact_blob_path(data_dir: &Path, sha256: &str) -> PathBuf {
    packs_root(data_dir)
        .join("artifacts")
        .join("sha256")
        .join(sha256)
}

/// Directory storing diagnostic log zips for one `(machine_id, pack_id)` pair.
pub fn pack_logs_dir(data_dir: &Path, machine_id: Uuid, pack_id: Uuid) -> PathBuf {
    packs_root(data_dir)
        .join("logs")
        .join(machine_id.to_string())
        .join(pack_id.to_string())
}

/// Path of one collected diagnostic log zip for `(machine_id, pack_id, job_id)`.
pub fn pack_logs_zip(data_dir: &Path, machine_id: Uuid, pack_id: Uuid, job_id: Uuid) -> PathBuf {
    pack_logs_dir(data_dir, machine_id, pack_id).join(format!("{job_id}.zip"))
}

/// Directory storing runbook execution results and captured bundles for one machine.
pub fn runbook_runs_dir(data_dir: &Path, machine_id: Uuid) -> PathBuf {
    packs_root(data_dir)
        .join("runbooks")
        .join(machine_id.to_string())
}

/// Path of a runbook diagnostic bundle zip (`<data_dir>/packs/runbooks/<machine_id>/<job_id>.zip`).
pub fn runbook_bundle_zip(data_dir: &Path, machine_id: Uuid, job_id: Uuid) -> PathBuf {
    runbook_runs_dir(data_dir, machine_id).join(format!("{job_id}.zip"))
}

/// Path of persisted scrubbed [`lab_core::RunbookRunResult`] JSON for a completed runbook job.
pub fn runbook_result_json(data_dir: &Path, machine_id: Uuid, job_id: Uuid) -> PathBuf {
    runbook_runs_dir(data_dir, machine_id).join(format!("{job_id}.result.json"))
}

/// Parse an OS path parameter (`windows`, `linux`, `mac_os`).
pub fn parse_os(raw: &str) -> LabResult<OsFamily> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" => Ok(OsFamily::Windows),
        "linux" => Ok(OsFamily::Linux),
        "mac_os" | "macos" => Ok(OsFamily::MacOs),
        other => Err(LabError::invalid(
            format!("unknown OS '{other}'"),
            Some("Use 'windows', 'linux', or 'mac_os'."),
        )),
    }
}

/// Human-readable label for an [`OsFamily`].
pub const fn os_label(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "Windows",
        OsFamily::Linux => "Linux",
        OsFamily::MacOs => "macOS",
    }
}

/// Database string value for an [`OsFamily`].
pub const fn os_db_str(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "windows",
        OsFamily::Linux => "linux",
        OsFamily::MacOs => "mac_os",
    }
}

/// Automatic safety snapshot name taken before installing a pack.
pub fn pack_safety_snapshot(pack_slug: &str) -> String {
    format!("before-{pack_slug}")
}

/// Automatic safety snapshot name taken before running a runbook with `safety_snapshot = true`.
pub fn runbook_safety_snapshot(runbook_slug: &str) -> String {
    format!("before-run-{runbook_slug}")
}

/// Validate a plain file name (no path separators, NULs, or traversal segments).
pub fn validate_file_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(LabError::invalid(
            format!("'{raw}' is not a valid file name"),
            Some("Provide a plain file name without directory separators."),
        ));
    }
    Ok(name.to_owned())
}

/// Sync `*.pack.toml` and `*.runbook.toml` manifests from `dir` into PostgreSQL as
/// `source = 'gitops'` records.
///
/// Existing non-GitOps rows with a colliding slug are rejected with a clear error rather than
/// silently overwritten. `GitOps` rows whose files were removed from `dir` are pruned when no
/// profiles or machine installations reference them.
pub async fn sync_packs_dir(db: &Db, dir: &Path) -> LabResult<PackSyncResponse> {
    let mut read_dir = tokio::fs::read_dir(dir).await.map_err(|e| {
        LabError::invalid(
            format!("cannot read packs_dir '{}': {e}", dir.display()),
            Some("Verify packs_dir exists and is readable by labd."),
        )
    })?;

    let mut pack_files = Vec::new();
    let mut runbook_files = Vec::new();
    while let Some(entry) = read_dir.next_entry().await.map_err(internal)? {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".pack.toml") {
            pack_files.push(path);
        } else if name.ends_with(".runbook.toml") {
            runbook_files.push(path);
        }
    }
    pack_files.sort();
    runbook_files.sort();

    let mut resp = PackSyncResponse::default();
    let mut active_pack_slugs = HashSet::new();
    let mut active_runbook_slugs = HashSet::new();

    for path in pack_files {
        let text = tokio::fs::read_to_string(&path).await.map_err(|e| {
            LabError::invalid(format!("cannot read pack '{}': {e}", path.display()), None)
        })?;
        let manifest = PackManifest::from_toml(&text).map_err(|e| {
            LabError::invalid(
                format!("invalid pack manifest '{}': {e}", path.display()),
                e.hint(),
            )
        })?;
        manifest.validate().map_err(|e| {
            LabError::invalid(
                format!("pack manifest '{}' failed validation: {e}", path.display()),
                e.hint(),
            )
        })?;
        if !active_pack_slugs.insert(manifest.slug.to_ascii_lowercase()) {
            return Err(LabError::conflict(
                format!(
                    "duplicate pack slug '{}' found in packs_dir '{}'",
                    manifest.slug,
                    dir.display()
                ),
                Some("Ensure each .pack.toml in packs_dir has a unique slug."),
            ));
        }
        store::upsert_gitops_pack(db, &manifest).await?;
        resp.synced_packs.push(manifest.slug);
    }

    for path in runbook_files {
        let text = tokio::fs::read_to_string(&path).await.map_err(|e| {
            LabError::invalid(
                format!("cannot read runbook '{}': {e}", path.display()),
                None,
            )
        })?;
        let manifest = RunbookManifest::from_toml(&text).map_err(|e| {
            LabError::invalid(
                format!("invalid runbook manifest '{}': {e}", path.display()),
                e.hint(),
            )
        })?;
        manifest.validate().map_err(|e| {
            LabError::invalid(
                format!(
                    "runbook manifest '{}' failed validation: {e}",
                    path.display()
                ),
                e.hint(),
            )
        })?;
        if !active_runbook_slugs.insert(manifest.slug.to_ascii_lowercase()) {
            return Err(LabError::conflict(
                format!(
                    "duplicate runbook slug '{}' found in packs_dir '{}'",
                    manifest.slug,
                    dir.display()
                ),
                Some("Ensure each .runbook.toml in packs_dir has a unique slug."),
            ));
        }
        store::upsert_gitops_runbook(db, &manifest).await?;
        resp.synced_runbooks.push(manifest.slug);
    }

    resp.removed_packs = store::prune_missing_gitops_packs(db, &active_pack_slugs).await?;
    resp.removed_runbooks = store::prune_missing_gitops_runbooks(db, &active_runbook_slugs).await?;
    Ok(resp)
}

/// Sync `config.packs_dir` on controller startup when configured.
pub async fn sync_packs_dir_if_configured(db: &Db, config: &Config) -> LabResult<()> {
    let Some(dir) = &config.packs_dir else {
        return Ok(());
    };
    let resp = sync_packs_dir(db, dir).await?;
    tracing::info!(
        packs_dir = %dir.display(),
        synced_packs = resp.synced_packs.len(),
        synced_runbooks = resp.synced_runbooks.len(),
        removed_packs = resp.removed_packs.len(),
        removed_runbooks = resp.removed_runbooks.len(),
        "synced packs_dir manifests"
    );
    Ok(())
}
