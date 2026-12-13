-- Multi-node fleet selectors, 4-tier RBAC, groups/projects, private-by-default
-- machine visibility/sharing/tags, and global + shareable user packs/profiles/runbooks.

-- ---------- 1. Expand user & invite roles to 4-tier RBAC ----------

DO $$
DECLARE
    r RECORD;
BEGIN
    FOR r IN
        SELECT c.conrelid::regclass AS tbl, c.conname
        FROM pg_constraint c
        WHERE c.contype = 'c'
          AND c.conrelid IN ('users'::regclass, 'user_invites'::regclass)
          AND EXISTS (
              SELECT 1
              FROM pg_attribute a
              WHERE a.attrelid = c.conrelid
                AND a.attnum = ANY(c.conkey)
                AND a.attname = 'role'
          )
    LOOP
        EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', r.tbl, r.conname);
    END LOOP;
END
$$;

ALTER TABLE users
    ADD CONSTRAINT users_role_check
    CHECK (role IN ('admin', 'operator', 'member', 'viewer'));

ALTER TABLE user_invites
    ADD CONSTRAINT user_invites_role_check
    CHECK (role IN ('admin', 'operator', 'member', 'viewer'));

-- ---------- 2. Groups / Projects & Group Memberships ----------

CREATE TABLE groups (
    id                    UUID PRIMARY KEY,
    slug                  TEXT NOT NULL,
    name                  TEXT NOT NULL,
    description           TEXT NOT NULL DEFAULT '',
    quota_max_vcpus       BIGINT NULL,
    quota_max_memory_mib  BIGINT NULL,
    quota_max_disk_gib    BIGINT NULL,
    quota_max_running     BIGINT NULL,
    created_at            TIMESTAMPTZ NOT NULL,
    updated_at            TIMESTAMPTZ NOT NULL
);

CREATE UNIQUE INDEX groups_slug_lower_idx
    ON groups (LOWER(slug));

CREATE TABLE group_members (
    group_id    UUID NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    user_id     UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    group_role  TEXT NOT NULL DEFAULT 'member'
                CHECK (group_role IN ('manager', 'member')),
    added_at    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (group_id, user_id)
);

CREATE INDEX group_members_user_id_idx
    ON group_members (user_id);

-- ---------- 3. Machine Visibility, Groups, Tags & Direct Shares ----------

ALTER TABLE machines
    ADD COLUMN visibility TEXT NOT NULL DEFAULT 'private'
        CHECK (visibility IN ('private', 'group', 'everyone')),
    ADD COLUMN group_id UUID NULL REFERENCES groups(id) ON DELETE SET NULL,
    ADD COLUMN tags JSONB NOT NULL DEFAULT '[]'::jsonb;

UPDATE machines
SET visibility = CASE WHEN shared THEN 'everyone' ELSE 'private' END;

CREATE INDEX machines_group_id_idx
    ON machines (group_id)
    WHERE group_id IS NOT NULL;

CREATE INDEX machines_tags_gin_idx
    ON machines USING GIN (tags);

CREATE TABLE machine_shares (
    machine_id  UUID NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    user_id     UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    access      TEXT NOT NULL DEFAULT 'view'
                CHECK (access IN ('view', 'control')),
    created_at  TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (machine_id, user_id)
);

CREATE INDEX machine_shares_user_id_idx
    ON machine_shares (user_id);

-- ---------- 4. Image Node Label Requirements ----------

ALTER TABLE images
    ADD COLUMN required_node_labels JSONB NOT NULL DEFAULT '[]'::jsonb;

-- ---------- 5. Global + Shareable User Software Packs ----------

ALTER TABLE software_packs
    ADD COLUMN scope TEXT NOT NULL DEFAULT 'global'
        CHECK (scope IN ('global', 'user')),
    ADD COLUMN owner_id UUID NULL REFERENCES users(id) ON DELETE CASCADE,
    ADD COLUMN visibility TEXT NOT NULL DEFAULT 'everyone'
        CHECK (visibility IN ('private', 'scoped', 'everyone')),
    ADD COLUMN allowed_roles JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN required_node_labels JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD CONSTRAINT software_packs_scope_owner_check
        CHECK ((scope = 'global' AND owner_id IS NULL) OR (scope = 'user' AND owner_id IS NOT NULL));

DROP INDEX IF EXISTS software_packs_slug_lower_idx;

CREATE UNIQUE INDEX software_packs_global_slug_idx
    ON software_packs (LOWER(slug))
    WHERE scope = 'global';

CREATE UNIQUE INDEX software_packs_user_slug_idx
    ON software_packs (owner_id, LOWER(slug))
    WHERE scope = 'user';

CREATE INDEX software_packs_owner_id_idx
    ON software_packs (owner_id)
    WHERE owner_id IS NOT NULL;

CREATE TABLE pack_access_groups (
    pack_id   UUID NOT NULL REFERENCES software_packs(id) ON DELETE CASCADE,
    group_id  UUID NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    PRIMARY KEY (pack_id, group_id)
);

CREATE INDEX pack_access_groups_group_id_idx
    ON pack_access_groups (group_id);

CREATE TABLE pack_access_users (
    pack_id   UUID NOT NULL REFERENCES software_packs(id) ON DELETE CASCADE,
    user_id   UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (pack_id, user_id)
);

CREATE INDEX pack_access_users_user_id_idx
    ON pack_access_users (user_id);

-- ---------- 6. Global + Shareable User Pack Profiles ----------

ALTER TABLE pack_profiles
    ADD COLUMN scope TEXT NOT NULL DEFAULT 'global'
        CHECK (scope IN ('global', 'user')),
    ADD COLUMN owner_id UUID NULL REFERENCES users(id) ON DELETE CASCADE,
    ADD COLUMN visibility TEXT NOT NULL DEFAULT 'everyone'
        CHECK (visibility IN ('private', 'scoped', 'everyone')),
    ADD COLUMN allowed_roles JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD CONSTRAINT pack_profiles_scope_owner_check
        CHECK ((scope = 'global' AND owner_id IS NULL) OR (scope = 'user' AND owner_id IS NOT NULL));

DROP INDEX IF EXISTS pack_profiles_name_lower_idx;

CREATE UNIQUE INDEX pack_profiles_global_name_idx
    ON pack_profiles (LOWER(name))
    WHERE scope = 'global';

CREATE UNIQUE INDEX pack_profiles_user_name_idx
    ON pack_profiles (owner_id, LOWER(name))
    WHERE scope = 'user';

CREATE INDEX pack_profiles_owner_id_idx
    ON pack_profiles (owner_id)
    WHERE owner_id IS NOT NULL;

CREATE TABLE pack_profile_access_groups (
    profile_id  UUID NOT NULL REFERENCES pack_profiles(id) ON DELETE CASCADE,
    group_id    UUID NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    PRIMARY KEY (profile_id, group_id)
);

CREATE INDEX pack_profile_access_groups_group_id_idx
    ON pack_profile_access_groups (group_id);

CREATE TABLE pack_profile_access_users (
    profile_id  UUID NOT NULL REFERENCES pack_profiles(id) ON DELETE CASCADE,
    user_id     UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (profile_id, user_id)
);

CREATE INDEX pack_profile_access_users_user_id_idx
    ON pack_profile_access_users (user_id);

-- ---------- 7. Global + Shareable User Runbooks ----------

ALTER TABLE runbook_scripts
    ADD COLUMN scope TEXT NOT NULL DEFAULT 'global'
        CHECK (scope IN ('global', 'user')),
    ADD COLUMN owner_id UUID NULL REFERENCES users(id) ON DELETE CASCADE,
    ADD COLUMN visibility TEXT NOT NULL DEFAULT 'everyone'
        CHECK (visibility IN ('private', 'scoped', 'everyone')),
    ADD COLUMN allowed_roles JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD CONSTRAINT runbook_scripts_scope_owner_check
        CHECK ((scope = 'global' AND owner_id IS NULL) OR (scope = 'user' AND owner_id IS NOT NULL));

DROP INDEX IF EXISTS runbook_scripts_slug_lower_idx;

CREATE UNIQUE INDEX runbook_scripts_global_slug_idx
    ON runbook_scripts (LOWER(slug))
    WHERE scope = 'global';

CREATE UNIQUE INDEX runbook_scripts_user_slug_idx
    ON runbook_scripts (owner_id, LOWER(slug))
    WHERE scope = 'user';

CREATE INDEX runbook_scripts_owner_id_idx
    ON runbook_scripts (owner_id)
    WHERE owner_id IS NOT NULL;

CREATE TABLE runbook_access_groups (
    runbook_id  UUID NOT NULL REFERENCES runbook_scripts(id) ON DELETE CASCADE,
    group_id    UUID NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    PRIMARY KEY (runbook_id, group_id)
);

CREATE INDEX runbook_access_groups_group_id_idx
    ON runbook_access_groups (group_id);

CREATE TABLE runbook_access_users (
    runbook_id  UUID NOT NULL REFERENCES runbook_scripts(id) ON DELETE CASCADE,
    user_id     UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (runbook_id, user_id)
);

CREATE INDEX runbook_access_users_user_id_idx
    ON runbook_access_users (user_id);
