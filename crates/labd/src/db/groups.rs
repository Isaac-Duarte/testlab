//! Project/team groups, group memberships, and user directory persistence
//! (`groups` and `group_members` tables).

use std::collections::HashMap;

use lab_core::{
    Group, GroupMember, GroupMembershipSummary, GroupQuota, GroupRole, LabError, LabResult, Role,
    UserSummary,
};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Db, DbExt, dec, enc, is_unique_violation, now};

#[derive(FromRow)]
struct GroupRow {
    id: Uuid,
    slug: String,
    name: String,
    description: String,
    quota_max_vcpus: Option<i64>,
    quota_max_memory_mib: Option<i64>,
    quota_max_disk_gib: Option<i64>,
    quota_max_running: Option<i64>,
    member_count: i64,
    machine_count: i64,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
}

impl From<GroupRow> for Group {
    fn from(r: GroupRow) -> Self {
        let quota = if r.quota_max_vcpus.is_some()
            || r.quota_max_memory_mib.is_some()
            || r.quota_max_disk_gib.is_some()
            || r.quota_max_running.is_some()
        {
            Some(GroupQuota {
                max_vcpus: r.quota_max_vcpus.map(|v| v.max(0) as u32),
                max_memory_mib: r.quota_max_memory_mib.map(|v| v.max(0) as u64),
                max_disk_gib: r.quota_max_disk_gib.map(|v| v.max(0) as u64),
                max_running: r.quota_max_running.map(|v| v.max(0) as u32),
            })
        } else {
            None
        };
        Self {
            id: r.id,
            slug: r.slug,
            name: r.name,
            description: r.description,
            quota,
            member_count: r.member_count.max(0) as u32,
            machine_count: r.machine_count.max(0) as u32,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(FromRow)]
struct GroupMemberRow {
    user_id: Uuid,
    user_login: String,
    user_display_name: String,
    user_role: String,
    group_role: String,
    added_at: OffsetDateTime,
}

impl TryFrom<GroupMemberRow> for GroupMember {
    type Error = LabError;

    fn try_from(r: GroupMemberRow) -> LabResult<Self> {
        Ok(Self {
            user_id: r.user_id,
            user_login: r.user_login,
            user_display_name: r.user_display_name,
            user_role: dec(&r.user_role)?,
            group_role: dec(&r.group_role)?,
            added_at: r.added_at,
        })
    }
}

#[derive(FromRow)]
struct MembershipSummaryRow {
    user_id: Uuid,
    group_id: Uuid,
    group_slug: String,
    group_name: String,
    group_role: String,
}

#[derive(FromRow)]
struct UserSummaryRow {
    id: Uuid,
    login: String,
    display_name: String,
    role: String,
}

macro_rules! group_select {
    ($tail:literal) => {
        concat!(
            "SELECT g.id, g.slug, g.name, g.description, ",
            "g.quota_max_vcpus, g.quota_max_memory_mib, g.quota_max_disk_gib, g.quota_max_running, ",
            "(SELECT COUNT(*) FROM group_members gm WHERE gm.group_id = g.id) AS member_count, ",
            "(SELECT COUNT(*) FROM machines m WHERE m.group_id = g.id) AS machine_count, ",
            "g.created_at, g.updated_at ",
            "FROM groups g ",
            $tail
        )
    };
}

fn quota_cols(quota: Option<&GroupQuota>) -> (Option<i64>, Option<i64>, Option<i64>, Option<i64>) {
    match quota {
        Some(q) => (
            q.max_vcpus.map(i64::from),
            q.max_memory_mib.map(|v| v as i64),
            q.max_disk_gib.map(|v| v as i64),
            q.max_running.map(i64::from),
        ),
        None => (None, None, None, None),
    }
}

/// List all groups sorted case-insensitively by display name.
pub async fn list_groups(db: &Db) -> LabResult<Vec<Group>> {
    let rows: Vec<GroupRow> =
        sqlx::query_as(group_select!("ORDER BY LOWER(g.name), LOWER(g.slug)"))
            .fetch_all(db)
            .await
            .db()?;
    Ok(rows.into_iter().map(Group::from).collect())
}

/// Fetch one group by UUID.
pub async fn get_group(db: &Db, id: Uuid) -> LabResult<Option<Group>> {
    let row: Option<GroupRow> = sqlx::query_as(group_select!("WHERE g.id = $1"))
        .bind(id)
        .fetch_optional(db)
        .await
        .db()?;
    Ok(row.map(Group::from))
}

/// Create a new group, returning `409 Conflict` if the slug is already taken.
pub async fn create_group(
    db: &Db,
    slug: &str,
    name: &str,
    description: &str,
    quota: Option<&GroupQuota>,
) -> LabResult<Group> {
    let id = Uuid::new_v4();
    let ts = now();
    let (vcpus, mem, disk, running) = quota_cols(quota);
    let res = sqlx::query(
        "INSERT INTO groups (
             id, slug, name, description,
             quota_max_vcpus, quota_max_memory_mib, quota_max_disk_gib, quota_max_running,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)",
    )
    .bind(id)
    .bind(slug)
    .bind(name)
    .bind(description)
    .bind(vcpus)
    .bind(mem)
    .bind(disk)
    .bind(running)
    .bind(ts)
    .execute(db)
    .await;
    match res {
        Ok(_) => get_group(db, id)
            .await?
            .ok_or_else(|| LabError::Other("group vanished after insert".into())),
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            format!("A group with slug '{slug}' already exists"),
            Some("Choose a different group slug."),
        )
        .on_field("slug")),
        Err(e) => Err(crate::error::internal(e)),
    }
}

/// Update an existing group's metadata and optional quota caps.
pub async fn update_group(
    db: &Db,
    id: Uuid,
    slug: &str,
    name: &str,
    description: &str,
    quota: Option<&GroupQuota>,
) -> LabResult<Option<Group>> {
    let (vcpus, mem, disk, running) = quota_cols(quota);
    let res = sqlx::query(
        "UPDATE groups
         SET slug = $2,
             name = $3,
             description = $4,
             quota_max_vcpus = $5,
             quota_max_memory_mib = $6,
             quota_max_disk_gib = $7,
             quota_max_running = $8,
             updated_at = $9
         WHERE id = $1",
    )
    .bind(id)
    .bind(slug)
    .bind(name)
    .bind(description)
    .bind(vcpus)
    .bind(mem)
    .bind(disk)
    .bind(running)
    .bind(now())
    .execute(db)
    .await;
    match res {
        Ok(done) if done.rows_affected() == 0 => Ok(None),
        Ok(_) => get_group(db, id).await,
        Err(e) if is_unique_violation(&e) => Err(LabError::conflict(
            format!("A group with slug '{slug}' already exists"),
            Some("Choose a different group slug."),
        )
        .on_field("slug")),
        Err(e) => Err(crate::error::internal(e)),
    }
}

/// Delete a group by UUID. Returns `true` if a row was removed.
pub async fn delete_group(db: &Db, id: Uuid) -> LabResult<bool> {
    let res = sqlx::query("DELETE FROM groups WHERE id = $1")
        .bind(id)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// List all members of a group, managers first then alphabetically by display name.
pub async fn list_group_members(db: &Db, group_id: Uuid) -> LabResult<Vec<GroupMember>> {
    let rows: Vec<GroupMemberRow> = sqlx::query_as(
        "SELECT gm.user_id, u.login AS user_login, u.display_name AS user_display_name,
                u.role AS user_role, gm.group_role, gm.added_at
         FROM group_members gm
         JOIN users u ON u.id = gm.user_id
         WHERE gm.group_id = $1
         ORDER BY (gm.group_role = 'manager') DESC, LOWER(u.display_name), LOWER(u.login)",
    )
    .bind(group_id)
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter().map(GroupMember::try_from).collect()
}

/// Return a user's [`GroupRole`] in `group_id`, or `None` if not a member.
pub async fn get_group_member_role(
    db: &Db,
    group_id: Uuid,
    user_id: Uuid,
) -> LabResult<Option<GroupRole>> {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT group_role FROM group_members WHERE group_id = $1 AND user_id = $2",
    )
    .bind(group_id)
    .bind(user_id)
    .fetch_optional(db)
    .await
    .db()?;
    raw.as_deref().map(dec).transpose()
}

/// Add a user to a group (or update their `group_role` if already a member).
pub async fn upsert_group_member(
    db: &Db,
    group_id: Uuid,
    user_id: Uuid,
    role: GroupRole,
) -> LabResult<GroupMember> {
    let ts = now();
    sqlx::query(
        "INSERT INTO group_members (group_id, user_id, group_role, added_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (group_id, user_id) DO UPDATE SET group_role = EXCLUDED.group_role",
    )
    .bind(group_id)
    .bind(user_id)
    .bind(enc(&role)?)
    .bind(ts)
    .execute(db)
    .await
    .db()?;

    let row: GroupMemberRow = sqlx::query_as(
        "SELECT gm.user_id, u.login AS user_login, u.display_name AS user_display_name,
                u.role AS user_role, gm.group_role, gm.added_at
         FROM group_members gm
         JOIN users u ON u.id = gm.user_id
         WHERE gm.group_id = $1 AND gm.user_id = $2",
    )
    .bind(group_id)
    .bind(user_id)
    .fetch_one(db)
    .await
    .db()?;
    GroupMember::try_from(row)
}

/// Update an existing member's role in a group; returns `None` if not a member.
pub async fn update_group_member_role(
    db: &Db,
    group_id: Uuid,
    user_id: Uuid,
    role: GroupRole,
) -> LabResult<Option<GroupMember>> {
    let res = sqlx::query(
        "UPDATE group_members SET group_role = $3 WHERE group_id = $1 AND user_id = $2",
    )
    .bind(group_id)
    .bind(user_id)
    .bind(enc(&role)?)
    .execute(db)
    .await
    .db()?;
    if res.rows_affected() == 0 {
        return Ok(None);
    }
    let row: Option<GroupMemberRow> = sqlx::query_as(
        "SELECT gm.user_id, u.login AS user_login, u.display_name AS user_display_name,
                u.role AS user_role, gm.group_role, gm.added_at
         FROM group_members gm
         JOIN users u ON u.id = gm.user_id
         WHERE gm.group_id = $1 AND gm.user_id = $2",
    )
    .bind(group_id)
    .bind(user_id)
    .fetch_optional(db)
    .await
    .db()?;
    row.map(GroupMember::try_from).transpose()
}

/// Remove a user from a group. Returns `true` if a membership row was deleted.
pub async fn remove_group_member(db: &Db, group_id: Uuid, user_id: Uuid) -> LabResult<bool> {
    let res = sqlx::query("DELETE FROM group_members WHERE group_id = $1 AND user_id = $2")
        .bind(group_id)
        .bind(user_id)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// List compact group memberships for a single user, sorted by group name.
pub async fn list_user_group_memberships(
    db: &Db,
    user_id: Uuid,
) -> LabResult<Vec<GroupMembershipSummary>> {
    let rows: Vec<MembershipSummaryRow> = sqlx::query_as(
        "SELECT gm.user_id, gm.group_id, g.slug AS group_slug, g.name AS group_name, gm.group_role
         FROM group_members gm
         JOIN groups g ON g.id = gm.group_id
         WHERE gm.user_id = $1
         ORDER BY LOWER(g.name), LOWER(g.slug)",
    )
    .bind(user_id)
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|r| {
            Ok(GroupMembershipSummary {
                group_id: r.group_id,
                group_slug: r.group_slug,
                group_name: r.group_name,
                group_role: dec(&r.group_role)?,
            })
        })
        .collect()
}

/// Batch-load compact group memberships for all users (`user_id -> Vec<GroupMembershipSummary>`).
pub async fn list_all_user_group_memberships(
    db: &Db,
) -> LabResult<HashMap<Uuid, Vec<GroupMembershipSummary>>> {
    let rows: Vec<MembershipSummaryRow> = sqlx::query_as(
        "SELECT gm.user_id, gm.group_id, g.slug AS group_slug, g.name AS group_name, gm.group_role
         FROM group_members gm
         JOIN groups g ON g.id = gm.group_id
         ORDER BY LOWER(g.name), LOWER(g.slug)",
    )
    .fetch_all(db)
    .await
    .db()?;
    let mut map: HashMap<Uuid, Vec<GroupMembershipSummary>> = HashMap::new();
    for r in rows {
        map.entry(r.user_id)
            .or_default()
            .push(GroupMembershipSummary {
                group_id: r.group_id,
                group_slug: r.group_slug,
                group_name: r.group_name,
                group_role: dec(&r.group_role)?,
            });
    }
    Ok(map)
}

/// Active (non-disabled) users for sharing and collaborator pickers, sorted by display name.
pub async fn list_user_directory(db: &Db) -> LabResult<Vec<UserSummary>> {
    let rows: Vec<UserSummaryRow> = sqlx::query_as(
        "SELECT id, login, display_name, role
         FROM users
         WHERE disabled_at IS NULL
         ORDER BY LOWER(display_name), LOWER(login)",
    )
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|r| {
            Ok(UserSummary {
                id: r.id,
                login: r.login,
                display_name: r.display_name,
                role: dec::<Role>(&r.role)?,
            })
        })
        .collect()
}
