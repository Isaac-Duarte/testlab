//! PostgreSQL CRUD for ADR-0008 Software Packs, Pack Profiles, Artifacts, Machine Packs,
//! Guided Steps, Snapshots, and Runbook Scripts.

mod artifacts;
mod machine_packs;
mod packs;
mod profiles;
mod runbooks;
mod snapshots;

use std::collections::HashSet;

use lab_core::{PackManifest, PackProfile, RunbookScript, SoftwarePack};

use crate::auth::{AuthMethod, CurrentUser};

pub use artifacts::*;
pub use machine_packs::*;
pub use packs::*;
pub use profiles::*;
pub use runbooks::*;
pub use snapshots::*;

/// Whether the caller may see full admin authoring details (script bodies & non-`member_visible`
/// profile params). Per §9.7, ONLY human Admin sessions get unsanitized views; members AND all
/// Bearer API tokens receive sanitized views.
pub fn is_admin_human(user: &CurrentUser) -> bool {
    user.is_admin() && !matches!(user.auth_method(), AuthMethod::ApiToken(_))
}

/// Strip script bodies from a [`SoftwarePack`] for non-admin-human callers.
#[must_use]
pub fn sanitize_pack_for_caller(mut pack: SoftwarePack, user: &CurrentUser) -> SoftwarePack {
    if !is_admin_human(user) {
        pack.manifest = pack.manifest.sanitized_for_member();
    }
    pack
}

/// Strip non-`member_visible` parameters from a [`PackProfile`] for non-admin-human callers.
#[must_use]
pub fn sanitize_profile_for_caller(
    mut profile: PackProfile,
    manifest: &PackManifest,
    user: &CurrentUser,
) -> PackProfile {
    if !is_admin_human(user) {
        let visible: HashSet<&str> = manifest
            .params
            .iter()
            .filter(|p| p.member_visible)
            .map(|p| p.key.as_str())
            .collect();
        profile.params.retain(|k, _| visible.contains(k.as_str()));
    }
    profile
}

/// Strip script bodies from a [`RunbookScript`] for non-admin-human callers.
#[must_use]
pub fn sanitize_runbook_for_caller(
    mut runbook: RunbookScript,
    user: &CurrentUser,
) -> RunbookScript {
    if !is_admin_human(user) {
        runbook.manifest = runbook.manifest.sanitized_for_member();
    }
    runbook
}
