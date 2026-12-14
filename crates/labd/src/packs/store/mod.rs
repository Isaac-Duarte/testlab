//! PostgreSQL CRUD and unified RBAC/group/user access control for ADR-0008 Software Packs,
//! Pack Profiles, Artifacts, Machine Packs, Guided Steps, Snapshots, and Runbook Scripts.

mod artifacts;
mod common;
mod machine_packs;
mod packs;
mod profiles;
mod runbooks;
mod snapshots;

use std::collections::{BTreeSet, HashSet};

use lab_core::{
    LabError, LabResult, PackManifest, PackProfile, PackSource, ResourceScope, ResourceVisibility,
    Role, RunbookScript, SoftwarePack, SoftwarePackSummary,
};
use uuid::Uuid;

use crate::auth::{AuthMethod, CurrentUser};

pub use artifacts::*;
pub use machine_packs::*;
pub use packs::*;
pub use profiles::*;
pub use runbooks::*;
pub use snapshots::*;

/// Ownership scope and audience visibility metadata stored on a pack, profile, or runbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceAccessSpec {
    pub scope: ResourceScope,
    pub owner_id: Option<Uuid>,
    pub visibility: ResourceVisibility,
    pub allowed_roles: Vec<Role>,
    pub allowed_group_ids: Vec<Uuid>,
    pub shared_user_ids: Vec<Uuid>,
}

impl ResourceAccessSpec {
    /// Default global resource visible to every authenticated user (`scope = global`,
    /// `visibility = everyone`).
    pub const fn global_everyone() -> Self {
        Self {
            scope: ResourceScope::Global,
            owner_id: None,
            visibility: ResourceVisibility::Everyone,
            allowed_roles: Vec::new(),
            allowed_group_ids: Vec::new(),
            shared_user_ids: Vec::new(),
        }
    }

    /// Audit payload fragment recording scope and sharing configuration.
    pub fn audit_fields(&self) -> serde_json::Value {
        serde_json::json!({
            "scope": self.scope,
            "owner_id": self.owner_id,
            "visibility": self.visibility,
            "allowed_roles": self.allowed_roles,
            "allowed_group_ids": self.allowed_group_ids,
            "shared_user_ids": self.shared_user_ids,
        })
    }
}

/// Whether the caller authenticated via a human browser/cookie/CF Access session (not a Bearer
/// API token).
pub fn is_human_session(user: &CurrentUser) -> bool {
    !matches!(user.auth_method(), AuthMethod::ApiToken(_))
}

/// Whether the caller is a human Admin session (never Bearer API tokens).
pub fn is_admin_human(user: &CurrentUser) -> bool {
    user.0.role.is_admin() && is_human_session(user)
}

/// Reject `Viewer` role on any mutating or executing pack/runbook operation.
pub fn require_not_viewer(user: &CurrentUser, action: &str) -> LabResult<()> {
    if user.0.role.is_viewer() {
        return Err(LabError::forbidden(
            format!("Viewers have read-only access and cannot {action}"),
            Some("Ask an admin to upgrade your role to member or operator."),
        ));
    }
    Ok(())
}

/// Canonicalize roles (in [`Role::ALL`] order) and sorted deduplicated UUID lists, enforcing that
/// `visibility == Scoped` specifies at least one role, group, or direct user.
pub fn normalize_and_validate_access(
    scope: ResourceScope,
    owner_id: Option<Uuid>,
    visibility: ResourceVisibility,
    allowed_roles: Vec<Role>,
    allowed_group_ids: Vec<Uuid>,
    shared_user_ids: Vec<Uuid>,
) -> LabResult<ResourceAccessSpec> {
    if scope == ResourceScope::Global && owner_id.is_some() {
        return Err(LabError::invalid(
            "global resources cannot have an owner_id",
            None,
        ));
    }
    if scope == ResourceScope::User && owner_id.is_none() {
        return Err(LabError::invalid(
            "user-scoped resources require an owner_id",
            None,
        ));
    }

    if visibility != ResourceVisibility::Scoped {
        return Ok(ResourceAccessSpec {
            scope,
            owner_id,
            visibility,
            allowed_roles: Vec::new(),
            allowed_group_ids: Vec::new(),
            shared_user_ids: Vec::new(),
        });
    }

    let role_set: HashSet<Role> = allowed_roles.into_iter().collect();
    let roles: Vec<Role> = Role::ALL
        .iter()
        .copied()
        .filter(|r| role_set.contains(r))
        .collect();
    let groups: Vec<Uuid> = allowed_group_ids
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let users: Vec<Uuid> = shared_user_ids
        .into_iter()
        .filter(|uid| Some(*uid) != owner_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if roles.is_empty() && groups.is_empty() && users.is_empty() {
        return Err(LabError::invalid(
            "scoped visibility requires at least one allowed role, group, or shared user",
            Some(
                "Select at least one role, group, or user, or set visibility to 'private' or 'everyone'.",
            ),
        )
        .on_field("visibility"));
    }

    Ok(ResourceAccessSpec {
        scope,
        owner_id,
        visibility,
        allowed_roles: roles,
        allowed_group_ids: groups,
        shared_user_ids: users,
    })
}

/// Resolve and authorize ownership scope + audience visibility when creating a pack, profile, or
/// runbook.
pub fn resolve_create_access(
    user: &CurrentUser,
    req_scope: Option<ResourceScope>,
    req_visibility: Option<ResourceVisibility>,
    req_roles: Option<&[Role]>,
    req_groups: Option<&[Uuid]>,
    req_users: Option<&[Uuid]>,
) -> LabResult<ResourceAccessSpec> {
    user.require_human_session()?;
    require_not_viewer(user, "create packs, profiles, or runbooks")?;

    let (scope, owner_id) = match req_scope {
        Some(ResourceScope::Global) => {
            if !user.0.role.is_operator_or_admin() {
                return Err(LabError::forbidden(
                    "Only admins and operators can create global resources",
                    Some("Omit scope or set scope to 'user' to create a personal resource."),
                ));
            }
            (ResourceScope::Global, None)
        }
        Some(ResourceScope::User) => (ResourceScope::User, Some(user.0.id)),
        None => {
            if user.0.role.is_operator_or_admin() {
                (ResourceScope::Global, None)
            } else {
                (ResourceScope::User, Some(user.0.id))
            }
        }
    };

    let visibility = req_visibility.unwrap_or(match scope {
        ResourceScope::Global => ResourceVisibility::Everyone,
        ResourceScope::User => ResourceVisibility::Private,
    });

    normalize_and_validate_access(
        scope,
        owner_id,
        visibility,
        req_roles.map(ToOwned::to_owned).unwrap_or_default(),
        req_groups.map(ToOwned::to_owned).unwrap_or_default(),
        req_users.map(ToOwned::to_owned).unwrap_or_default(),
    )
}

/// Merge and validate updated audience visibility fields onto an existing resource's immutable
/// `(scope, owner_id)`.
pub fn resolve_update_access(
    existing: &ResourceAccessSpec,
    req_visibility: Option<ResourceVisibility>,
    req_roles: Option<&[Role]>,
    req_groups: Option<&[Uuid]>,
    req_users: Option<&[Uuid]>,
) -> LabResult<ResourceAccessSpec> {
    let visibility = req_visibility.unwrap_or(existing.visibility);
    let roles = req_roles.map_or_else(|| existing.allowed_roles.clone(), ToOwned::to_owned);
    let groups = req_groups.map_or_else(|| existing.allowed_group_ids.clone(), ToOwned::to_owned);
    let users = req_users.map_or_else(|| existing.shared_user_ids.clone(), ToOwned::to_owned);
    normalize_and_validate_access(
        existing.scope,
        existing.owner_id,
        visibility,
        roles,
        groups,
        users,
    )
}

/// Unified read/use visibility rule for Software Packs, Pack Profiles, and Runbooks.
pub fn can_view_resource(
    scope: ResourceScope,
    owner_id: Option<Uuid>,
    visibility: ResourceVisibility,
    allowed_roles: &[Role],
    allowed_group_ids: &[Uuid],
    shared_user_ids: &[Uuid],
    user: &CurrentUser,
) -> bool {
    if user.0.role.is_admin() {
        return true;
    }
    if scope == ResourceScope::Global && user.0.role.is_operator_or_admin() {
        return true;
    }
    if owner_id == Some(user.0.id) {
        return true;
    }
    match visibility {
        ResourceVisibility::Private => false,
        ResourceVisibility::Everyone => true,
        ResourceVisibility::Scoped => {
            if shared_user_ids.contains(&user.0.id) {
                return true;
            }
            let has_roles = !allowed_roles.is_empty();
            let has_groups = !allowed_group_ids.is_empty();
            if !has_roles && !has_groups {
                return false;
            }
            let role_ok = !has_roles || allowed_roles.contains(&user.0.role);
            let group_ok = !has_groups
                || user
                    .0
                    .groups
                    .iter()
                    .any(|g| allowed_group_ids.contains(&g.group_id));
            role_ok && group_ok
        }
    }
}

/// Whether `user` has management authority over a resource (editing sharing/metadata, rotating
/// secrets, or deleting non-GitOps resources).
///
/// Requires a non-viewer human session:
/// - `Global`: Admin or Operator.
/// - `User`: owning user (non-viewer) or Admin (moderation).
pub fn can_manage_resource(
    scope: ResourceScope,
    owner_id: Option<Uuid>,
    user: &CurrentUser,
) -> bool {
    if !is_human_session(user) || user.0.role.is_viewer() {
        return false;
    }
    match scope {
        ResourceScope::Global => user.0.role.is_operator_or_admin(),
        ResourceScope::User => owner_id == Some(user.0.id) || user.0.role.is_admin(),
    }
}

/// Whether `user` may edit the manifest/content of a pack, profile, or runbook.
///
/// `GitOps` sources are manifest read-only (`false`), though Admin/Operator may still update
/// visibility/sharing metadata via [`can_manage_resource`].
pub fn can_edit_resource(
    scope: ResourceScope,
    owner_id: Option<Uuid>,
    source: PackSource,
    user: &CurrentUser,
) -> bool {
    if source == PackSource::Gitops {
        return false;
    }
    can_manage_resource(scope, owner_id, user)
}

/// Whether `user` may view unsanitized script bodies on a [`SoftwarePack`].
///
/// Requires a human session (all Bearer API tokens receive sanitized manifests) plus owner,
/// Admin, or Global+Operator authority.
pub fn can_see_pack_scripts(pack: &SoftwarePack, user: &CurrentUser) -> bool {
    is_human_session(user)
        && (pack.owner_id == Some(user.0.id)
            || user.0.role.is_admin()
            || (pack.scope == ResourceScope::Global && user.0.role.is_operator_or_admin()))
}

/// Whether `user` may view hidden (`member_visible = false`) params and reveal sealed secrets on
/// a [`PackProfile`].
///
/// Strict secret hygiene: for `User` profiles ONLY the owning human user may view hidden params
/// or reveal secrets; for `Global` profiles human Admins and Operators may.
pub fn can_see_profile_secrets_and_hidden_params(
    profile: &PackProfile,
    user: &CurrentUser,
) -> bool {
    is_human_session(user)
        && (profile.owner_id == Some(user.0.id)
            || (profile.scope == ResourceScope::Global && user.0.role.is_operator_or_admin()))
}

/// Whether `user` may view unsanitized script bodies on a [`RunbookScript`].
pub fn can_see_runbook_scripts(runbook: &RunbookScript, user: &CurrentUser) -> bool {
    is_human_session(user)
        && (runbook.owner_id == Some(user.0.id)
            || user.0.role.is_admin()
            || (runbook.scope == ResourceScope::Global && user.0.role.is_operator_or_admin()))
}

/// Whether `user` may manage/rotate secrets on a [`RunbookScript`].
pub fn can_see_runbook_secrets(runbook: &RunbookScript, user: &CurrentUser) -> bool {
    is_human_session(user)
        && (runbook.owner_id == Some(user.0.id)
            || (runbook.scope == ResourceScope::Global && user.0.role.is_operator_or_admin()))
}

/// Check visibility of a [`SoftwarePack`].
pub fn can_view_pack(pack: &SoftwarePack, user: &CurrentUser) -> bool {
    can_view_resource(
        pack.scope,
        pack.owner_id,
        pack.visibility,
        &pack.allowed_roles,
        &pack.allowed_group_ids,
        &pack.shared_user_ids,
        user,
    )
}

/// Check visibility of a [`SoftwarePackSummary`].
pub fn can_view_pack_summary(pack: &SoftwarePackSummary, user: &CurrentUser) -> bool {
    can_view_resource(
        pack.scope,
        pack.owner_id,
        pack.visibility,
        &pack.allowed_roles,
        &pack.allowed_group_ids,
        &pack.shared_user_ids,
        user,
    )
}

/// Check visibility of a [`PackProfile`] itself (callers must ALSO check [`can_view_pack`] on
/// its parent pack).
pub fn can_view_profile(profile: &PackProfile, user: &CurrentUser) -> bool {
    can_view_resource(
        profile.scope,
        profile.owner_id,
        profile.visibility,
        &profile.allowed_roles,
        &profile.allowed_group_ids,
        &profile.shared_user_ids,
        user,
    )
}

/// Check visibility of a [`RunbookScript`].
pub fn can_view_runbook(runbook: &RunbookScript, user: &CurrentUser) -> bool {
    can_view_resource(
        runbook.scope,
        runbook.owner_id,
        runbook.visibility,
        &runbook.allowed_roles,
        &runbook.allowed_group_ids,
        &runbook.shared_user_ids,
        user,
    )
}

/// Strip script bodies and populate `can_edit` on a [`SoftwarePack`] for `user`.
#[must_use]
pub fn sanitize_pack_for_caller(mut pack: SoftwarePack, user: &CurrentUser) -> SoftwarePack {
    pack.can_edit = can_edit_resource(pack.scope, pack.owner_id, pack.source, user);
    if !can_see_pack_scripts(&pack, user) {
        pack.manifest = pack.manifest.sanitized_for_member();
    }
    pack
}

/// Populate `can_edit` on a [`SoftwarePackSummary`] for `user`.
#[must_use]
pub fn prepare_pack_summary_for_caller(
    mut summary: SoftwarePackSummary,
    user: &CurrentUser,
) -> SoftwarePackSummary {
    summary.can_edit = can_edit_resource(summary.scope, summary.owner_id, summary.source, user);
    summary
}

/// Strip non-`member_visible` parameters and populate `can_edit` on a [`PackProfile`] for `user`.
#[must_use]
pub fn sanitize_profile_for_caller(
    mut profile: PackProfile,
    manifest: &PackManifest,
    user: &CurrentUser,
) -> PackProfile {
    profile.can_edit = can_manage_resource(profile.scope, profile.owner_id, user);
    if !can_see_profile_secrets_and_hidden_params(&profile, user) {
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

/// Strip script bodies and populate `can_edit` on a [`RunbookScript`] for `user`.
#[must_use]
pub fn sanitize_runbook_for_caller(
    mut runbook: RunbookScript,
    user: &CurrentUser,
) -> RunbookScript {
    runbook.can_edit = can_edit_resource(runbook.scope, runbook.owner_id, runbook.source, user);
    if !can_see_runbook_scripts(&runbook, user) {
        runbook.manifest = runbook.manifest.sanitized_for_member();
    }
    runbook
}

#[cfg(test)]
mod tests {
    use lab_core::{GroupMembershipSummary, GroupRole, Quota, User};

    use super::*;
    use crate::auth::TokenClaims;

    fn mk_user(id: Uuid, role: Role, groups: &[Uuid], token: bool) -> CurrentUser {
        let u = User {
            id,
            login: format!("{role}@example.com"),
            display_name: format!("{role}"),
            role,
            groups: groups
                .iter()
                .map(|&gid| GroupMembershipSummary {
                    group_id: gid,
                    group_slug: "g".into(),
                    group_name: "G".into(),
                    group_role: GroupRole::Member,
                })
                .collect(),
            quota: Quota {
                max_vcpus: 16,
                max_memory_mib: 32_768,
                max_disk_gib: 500,
                max_running: 8,
            },
            disabled: false,
            created_at: time::OffsetDateTime::now_utc(),
        };
        if token {
            CurrentUser::new(
                u,
                AuthMethod::ApiToken(TokenClaims {
                    id: Uuid::new_v4(),
                    name: "tok".into(),
                    token_prefix: "lab_test".into(),
                    scopes: vec![],
                    machine_prefix: None,
                    allowed_secret_refs: None,
                }),
            )
        } else {
            CurrentUser::new(u, AuthMethod::Dev)
        }
    }

    #[test]
    fn scoped_visibility_combines_role_and_group_with_direct_user_override() {
        let g1 = Uuid::new_v4();
        let g2 = Uuid::new_v4();
        let owner_id = Uuid::new_v4();
        let alice_id = Uuid::new_v4();
        let bob_id = Uuid::new_v4();
        let carol_id = Uuid::new_v4();

        let admin = mk_user(Uuid::new_v4(), Role::Admin, &[], false);
        let operator = mk_user(Uuid::new_v4(), Role::Operator, &[], false);
        let owner = mk_user(owner_id, Role::Member, &[], false);
        let matching_member = mk_user(alice_id, Role::Member, &[g1], false);
        let wrong_group_member = mk_user(bob_id, Role::Member, &[g2], false);
        let direct_viewer = mk_user(carol_id, Role::Viewer, &[], false);
        let other_viewer = mk_user(Uuid::new_v4(), Role::Viewer, &[g1], false);

        // Global pack scoped to (Member AND g1) OR direct user carol_id.
        let check_global = |u: &CurrentUser| {
            can_view_resource(
                ResourceScope::Global,
                None,
                ResourceVisibility::Scoped,
                &[Role::Member],
                &[g1],
                &[carol_id],
                u,
            )
        };
        assert!(check_global(&admin));
        assert!(check_global(&operator)); // Global + Operator -> always visible
        assert!(check_global(&matching_member));
        assert!(!check_global(&wrong_group_member));
        assert!(check_global(&direct_viewer)); // direct share overrides role/group
        assert!(!check_global(&other_viewer)); // right group, wrong role

        // User pack scoped to g1 only -> visible to owner, admin, any member of g1; hidden from operator not in g1.
        let check_user = |u: &CurrentUser| {
            can_view_resource(
                ResourceScope::User,
                Some(owner_id),
                ResourceVisibility::Scoped,
                &[],
                &[g1],
                &[],
                u,
            )
        };
        assert!(check_user(&admin));
        assert!(!check_user(&operator));
        assert!(check_user(&owner));
        assert!(check_user(&matching_member));
        assert!(check_user(&other_viewer));
        assert!(!check_user(&wrong_group_member));
    }

    #[test]
    fn resolve_create_access_enforces_roles_defaults_and_scoped_validation() {
        let admin = mk_user(Uuid::new_v4(), Role::Admin, &[], false);
        let operator = mk_user(Uuid::new_v4(), Role::Operator, &[], false);
        let member = mk_user(Uuid::new_v4(), Role::Member, &[], false);
        let viewer = mk_user(Uuid::new_v4(), Role::Viewer, &[], false);
        let token_admin = mk_user(Uuid::new_v4(), Role::Admin, &[], true);

        // Admin/Operator default to Global + Everyone.
        let a = resolve_create_access(&admin, None, None, None, None, None).unwrap();
        assert_eq!(a.scope, ResourceScope::Global);
        assert_eq!(a.owner_id, None);
        assert_eq!(a.visibility, ResourceVisibility::Everyone);

        let o = resolve_create_access(&operator, None, None, None, None, None).unwrap();
        assert_eq!(o.scope, ResourceScope::Global);
        assert_eq!(o.visibility, ResourceVisibility::Everyone);

        // Member defaults to User + Private, and cannot request Global.
        let m = resolve_create_access(&member, None, None, None, None, None).unwrap();
        assert_eq!(m.scope, ResourceScope::User);
        assert_eq!(m.owner_id, Some(member.0.id));
        assert_eq!(m.visibility, ResourceVisibility::Private);
        assert!(
            resolve_create_access(&member, Some(ResourceScope::Global), None, None, None, None)
                .is_err()
        );

        // Viewer and Bearer API token are always forbidden.
        assert!(resolve_create_access(&viewer, None, None, None, None, None).is_err());
        assert!(resolve_create_access(&token_admin, None, None, None, None, None).is_err());

        // Scoped with no targets is rejected with 400 Invalid.
        let err = resolve_create_access(
            &member,
            Some(ResourceScope::User),
            Some(ResourceVisibility::Scoped),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid");
    }

    #[test]
    fn edit_and_secret_visibility_enforce_human_owner_and_scope_boundaries() {
        let owner_id = Uuid::new_v4();
        let owner = mk_user(owner_id, Role::Member, &[], false);
        let owner_token = mk_user(owner_id, Role::Member, &[], true);
        let other_member = mk_user(Uuid::new_v4(), Role::Member, &[], false);
        let operator = mk_user(Uuid::new_v4(), Role::Operator, &[], false);
        let admin = mk_user(Uuid::new_v4(), Role::Admin, &[], false);
        let viewer = mk_user(owner_id, Role::Viewer, &[], false);

        assert!(can_edit_resource(
            ResourceScope::User,
            Some(owner_id),
            PackSource::Ui,
            &owner
        ));
        assert!(can_edit_resource(
            ResourceScope::User,
            Some(owner_id),
            PackSource::Ui,
            &admin
        ));
        assert!(!can_edit_resource(
            ResourceScope::User,
            Some(owner_id),
            PackSource::Ui,
            &operator
        ));
        assert!(!can_edit_resource(
            ResourceScope::User,
            Some(owner_id),
            PackSource::Ui,
            &other_member
        ));
        assert!(!can_edit_resource(
            ResourceScope::User,
            Some(owner_id),
            PackSource::Ui,
            &owner_token
        ));
        assert!(!can_edit_resource(
            ResourceScope::User,
            Some(owner_id),
            PackSource::Ui,
            &viewer
        ));
        assert!(!can_edit_resource(
            ResourceScope::Global,
            None,
            PackSource::Gitops,
            &admin
        ));
        assert!(can_edit_resource(
            ResourceScope::Global,
            None,
            PackSource::Ui,
            &operator
        ));
    }
}
