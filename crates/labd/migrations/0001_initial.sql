-- Testlab PostgreSQL 17 consolidated schema (ADR-0007 + ADR-0008).
--
-- Ids are UUID strings (or node slugs), timestamps are fixed-width UTC RFC 3339 strings
-- ("YYYY-MM-DDTHH:MM:SS.ffffffZ") so they sort lexicographically. Enum columns hold the
-- snake_case serde names of the lab-core types.

-- ---------- Users, Sessions, Invites, 2FA, API Tokens & Tours ----------

CREATE TABLE users (
    id                    TEXT PRIMARY KEY NOT NULL,
    login                 TEXT NOT NULL UNIQUE,          -- lowercased email / login name
    display_name          TEXT NOT NULL,
    role                  TEXT NOT NULL CHECK (role IN ('admin', 'member')),
    quota_max_vcpus       BIGINT NOT NULL,
    quota_max_memory_mib  BIGINT NOT NULL,
    quota_max_disk_gib    BIGINT NOT NULL,
    quota_max_running     BIGINT NOT NULL,
    password_hash         TEXT NULL,                     -- Argon2id (local auth mode)
    totp_secret_sealed    TEXT NULL,                     -- SecretBox AEAD (optional TOTP 2FA)
    totp_last_step        BIGINT NULL,                   -- replay protection: last accepted 30s step
    disabled_at           TEXT NULL,                     -- admin offboarding: blocks login/sessions/tokens
    created_at            TEXT NOT NULL,
    last_seen_at          TEXT NOT NULL
);

CREATE TABLE user_sessions (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash      TEXT NOT NULL UNIQUE,                -- SHA-256 of session cookie
    created_at      TEXT NOT NULL,
    expires_at      TEXT NOT NULL,
    last_seen_at    TEXT NOT NULL,
    revoked_at      TEXT NULL
);
CREATE INDEX user_sessions_user_id_idx ON user_sessions (user_id);

CREATE TABLE user_invites (
    id              TEXT PRIMARY KEY,
    email           TEXT NOT NULL,
    role            TEXT NOT NULL,                       -- 'admin' | 'member'
    purpose         TEXT NOT NULL DEFAULT 'invite',      -- 'invite' | 'password_reset'
    token_hash      TEXT NOT NULL UNIQUE,                -- SHA-256 of single-use token
    created_by      TEXT NOT NULL REFERENCES users(id),
    expires_at      TEXT NOT NULL,
    used_at         TEXT NULL,
    created_at      TEXT NOT NULL
);

CREATE TABLE user_totp_recovery_codes (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    code_hash       TEXT NOT NULL,
    used_at         TEXT NULL,
    created_at      TEXT NOT NULL
);
CREATE INDEX user_totp_recovery_codes_user_id_idx ON user_totp_recovery_codes (user_id);

CREATE TABLE api_tokens (
    id             TEXT PRIMARY KEY NOT NULL,
    user_id        TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name           TEXT NOT NULL,
    token_prefix   TEXT NOT NULL,
    token_hash     TEXT NOT NULL UNIQUE,
    scopes         TEXT NOT NULL,
    machine_prefix TEXT NULL,
    created_at     TEXT NOT NULL,
    expires_at     TEXT NULL,
    last_used_at   TEXT NULL,
    revoked_at     TEXT NULL
);
CREATE INDEX api_tokens_user ON api_tokens (user_id, created_at);
CREATE INDEX api_tokens_prefix ON api_tokens (token_prefix);

CREATE TABLE user_tours (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    tour    TEXT NOT NULL,
    seen_at TEXT NOT NULL,
    PRIMARY KEY (user_id, tour)
);

-- ---------- Compute Nodes & Onboarding ----------

CREATE TABLE nodes (
    id                  TEXT PRIMARY KEY,                -- slug, e.g. "local", "kvm-main", "mbp-m4"
    name                TEXT NOT NULL,
    provider            TEXT NOT NULL,                   -- 'libvirt' | 'tart'
    arch                TEXT NOT NULL DEFAULT '',
    token_prefix        TEXT NOT NULL UNIQUE,            -- 'labnode_<8hex>' for O(1) lookup
    token_hash          TEXT NOT NULL,                   -- lowercase hex SHA-256
    draining            BOOLEAN NOT NULL DEFAULT FALSE,
    schedulable         BOOLEAN NOT NULL DEFAULT TRUE,
    memory_reserve_mib  BIGINT NOT NULL DEFAULT 0,
    max_vms             INTEGER NULL,                    -- NULL = unlimited (KVM); 1..=2 (Tart)
    labels_json         TEXT NOT NULL DEFAULT '[]',
    capabilities_json   TEXT NOT NULL DEFAULT '{}',
    version             TEXT NULL,
    last_seen_at        TEXT NULL,                       -- RFC 3339 UTC
    created_at          TEXT NOT NULL
);

CREATE TABLE node_join_tokens (
    id                TEXT PRIMARY KEY,
    token_prefix      TEXT NOT NULL UNIQUE,              -- 'labjoin_<8hex>'
    token_hash        TEXT NOT NULL,                     -- lowercase hex SHA-256
    suggested_name    TEXT NULL,
    expected_provider TEXT NULL,                         -- optional pin ('libvirt' | 'tart')
    created_by        TEXT NOT NULL REFERENCES users(id),
    created_at        TEXT NOT NULL,
    expires_at        TEXT NOT NULL,
    used_at           TEXT NULL,
    used_by_node_id   TEXT NULL REFERENCES nodes(id) ON DELETE SET NULL
);

-- ---------- Machines, Guest Details, Snapshots, Archives & Recordings ----------

CREATE TABLE machines (
    id                       TEXT PRIMARY KEY NOT NULL,
    name                     TEXT NOT NULL,
    owner_id                 TEXT NOT NULL REFERENCES users(id),
    os                       TEXT NOT NULL,
    os_variant               TEXT NOT NULL,
    provider                 TEXT NOT NULL,
    node_id                  TEXT NOT NULL REFERENCES nodes(id),
    backend_ref              TEXT NOT NULL,
    state                    TEXT NOT NULL,
    vcpus                    BIGINT NOT NULL,
    memory_mib               BIGINT NOT NULL,
    disk_gib                 BIGINT NOT NULL,
    gpu                      BOOLEAN NOT NULL DEFAULT FALSE,
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_profile_id         TEXT NULL,
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_installed          BOOLEAN NOT NULL DEFAULT FALSE,
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_state              TEXT NOT NULL DEFAULT 'not_installed',
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_version            TEXT NULL,
    ip_address               TEXT NULL,
    notes                    TEXT NOT NULL DEFAULT '',
    shared                   BOOLEAN NOT NULL DEFAULT FALSE,
    imported                 BOOLEAN NOT NULL DEFAULT FALSE,
    created_at               TEXT NOT NULL,
    expires_at               TEXT NULL,
    state_changed_at         TEXT NOT NULL,
    disk_used_bytes          BIGINT NULL,
    keep_running             BOOLEAN NOT NULL DEFAULT FALSE,
    last_activity_at         TEXT NULL,
    expires_set_at           TEXT NULL,
    expiry_warned_at         TEXT NULL,
    idle_stopped_hours       BIGINT NULL,
    network_condition        TEXT NULL,
    network_error            TEXT NULL,
    disk_expand_pending      BOOLEAN NOT NULL DEFAULT FALSE,
    forked_from_machine_id   TEXT NULL,
    forked_from_machine_name TEXT NULL,
    forked_from_snapshot     TEXT NULL,
    setup_incomplete         BOOLEAN NOT NULL DEFAULT FALSE,
    restore_target_node_id   TEXT NULL REFERENCES nodes(id) ON DELETE SET NULL,
    UNIQUE (node_id, backend_ref),
    UNIQUE (owner_id, name)
);
CREATE INDEX machines_owner ON machines (owner_id);
CREATE INDEX machines_node ON machines (node_id);

CREATE TABLE machine_guest (
    machine_id      TEXT PRIMARY KEY NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    image_id        TEXT NULL,                           -- golden image (no FK: checked by labd)
    hostname        TEXT NOT NULL,
    username        TEXT NOT NULL,
    password        TEXT NOT NULL,
    password_sealed BOOLEAN NOT NULL DEFAULT FALSE,
    -- TEMP(phase-3): drop once SeedSpec replaces controller-local seed ISOs
    seed_path       TEXT NULL,
    created_at      TEXT NOT NULL
);
CREATE INDEX machine_guest_image ON machine_guest (image_id);

CREATE TABLE snapshot_meta (
    machine_id          TEXT NOT NULL,
    name                TEXT NOT NULL,
    created_by          TEXT NOT NULL,                   -- login
    created_at          TEXT NOT NULL,
    running             BOOLEAN NULL,
    packs_snapshot_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_state         TEXT NULL,
    PRIMARY KEY (machine_id, name)
);

CREATE TABLE machine_archives (
    machine_id      TEXT PRIMARY KEY NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    path            TEXT NOT NULL,
    size_bytes      BIGINT NOT NULL,
    archived_at     TEXT NOT NULL,
    snapshots_json  TEXT NOT NULL DEFAULT '[]'
);

CREATE TABLE console_recordings (
    id            TEXT PRIMARY KEY NOT NULL,
    machine_id    TEXT NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    machine_name  TEXT NOT NULL,
    started_by    TEXT NOT NULL,
    started_at    TEXT NOT NULL,
    ended_at      TEXT NULL,
    duration_secs BIGINT NULL,
    size_bytes    BIGINT NOT NULL DEFAULT 0,
    protocol      TEXT NOT NULL,
    file_path     TEXT NOT NULL,
    capped        BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX console_recordings_machine ON console_recordings (machine_id, started_at DESC);

-- ---------- Jobs, Logs, Timings, Audit, Settings & Instance ----------

CREATE TABLE jobs (
    id           TEXT PRIMARY KEY NOT NULL,
    kind         TEXT NOT NULL,
    state        TEXT NOT NULL,
    machine_id   TEXT NULL,                              -- no FK: job history outlives deleted machines
    user_id      TEXT NOT NULL REFERENCES users(id),
    message      TEXT NOT NULL DEFAULT '',
    progress     DOUBLE PRECISION NULL,
    eta_seconds  BIGINT NULL,
    error_json   TEXT NULL,                              -- lab_core::ApiError as JSON
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    steps_json   TEXT NOT NULL DEFAULT '[]',
    step_index   BIGINT NULL,
    step_label   TEXT NULL
);
CREATE INDEX jobs_machine ON jobs (machine_id, created_at);
CREATE INDEX jobs_state ON jobs (state);

CREATE TABLE job_log (
    id       BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    job_id   TEXT NOT NULL,                              -- no FK, like jobs.machine_id
    at       TEXT NOT NULL,
    message  TEXT NOT NULL
);
CREATE INDEX job_log_job ON job_log (job_id, id);

CREATE TABLE job_timings (
    id          BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    kind        TEXT NOT NULL,                           -- create, build, snapshot, make_image
    key         TEXT NOT NULL,                           -- catalog id (OS variant)
    seconds     BIGINT NOT NULL,
    finished_at TEXT NOT NULL
);
CREATE INDEX job_timings_kind_key ON job_timings (kind, key, id);

CREATE TABLE audit_log (
    id           BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    at           TEXT NOT NULL,
    user_id      TEXT NULL,                              -- NULL for system actions (reconciler)
    user_login   TEXT NOT NULL,
    action       TEXT NOT NULL,                          -- e.g. machine.create, user.update
    target_kind  TEXT NOT NULL,                          -- machine | job | user | node | ...
    target_id    TEXT NULL,
    detail_json  TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX audit_at ON audit_log (at);
CREATE INDEX audit_target_id ON audit_log (target_id, id DESC);

CREATE TABLE settings (
    key         TEXT PRIMARY KEY NOT NULL,
    value_json  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    updated_by  TEXT NULL
);

INSERT INTO settings (key, value_json, updated_at) VALUES
    ('default_quota',
     '{"max_vcpus":16,"max_memory_mib":32768,"max_disk_gib":400,"max_running":3}',
     '1970-01-01T00:00:00.000000Z'),
    ('lifecycle.idle_action',
     '"hibernate"',
     '1970-01-01T00:00:00.000000Z')
ON CONFLICT (key) DO NOTHING;

CREATE TABLE labd_instance (
    id           INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
    instance_id  TEXT NOT NULL,
    created_at   TEXT NOT NULL
);

-- ---------- Images, Active Build VMs & Resumable Upload Sessions ----------

CREATE TABLE images (
    id                  TEXT PRIMARY KEY NOT NULL,
    catalog_id          TEXT NOT NULL,
    kind                TEXT NOT NULL CHECK (kind IN ('iso', 'golden')),
    name                TEXT NOT NULL,
    path                TEXT NOT NULL,
    managed             BOOLEAN NOT NULL,
    state               TEXT NOT NULL CHECK (state IN ('pending', 'ready', 'failed')),
    size_bytes          BIGINT NULL,
    sha256              TEXT NULL,
    source_url          TEXT NULL,
    built_from          TEXT NULL,                       -- golden: the ISO image it was built from
    job_id              TEXT NULL,
    error               TEXT NULL,
    created_at          TEXT NOT NULL,
    custom              BOOLEAN NOT NULL DEFAULT FALSE,
    description         TEXT NULL,
    os                  TEXT NULL,
    created_by          TEXT NULL,                       -- users.id (no FK: users stay)
    source_machine_id   TEXT NULL,
    source_machine_name TEXT NULL,
    disk_gib            BIGINT NULL,
    baked_packs_json    JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_profile_id    TEXT NULL,
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_version       TEXT NULL,
    -- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*
    agent_first_boot    BOOLEAN NULL
);
CREATE INDEX images_catalog ON images (catalog_id, kind, state);

-- Persists in-flight golden/cloud build VM names per node so orphans are reaped on node reconnect (§3.2).
CREATE TABLE active_build_vms (
    node_id     TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    vm_name     TEXT NOT NULL,
    job_id      TEXT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (node_id, vm_name)
);

CREATE TABLE upload_sessions (
    id              TEXT PRIMARY KEY,
    node_id         TEXT NULL REFERENCES nodes(id) ON DELETE SET NULL,
    user_id         TEXT NULL REFERENCES users(id) ON DELETE SET NULL,
    job_id          TEXT NULL REFERENCES jobs(id) ON DELETE SET NULL,
    purpose         TEXT NOT NULL,                       -- 'golden' | 'archive' | 'iso' | 'pack_artifact'
    target_kind     TEXT NOT NULL,                       -- 'data' | 'archive' | 'library' | 'packs'
    storage_backend TEXT NOT NULL,                       -- 'r2' | 'local_fs'
    object_key      TEXT NOT NULL,
    r2_upload_id    TEXT NULL,
    part_size_bytes BIGINT NOT NULL,
    expected_sha256 TEXT NULL,
    max_bytes       BIGINT NOT NULL,
    written_bytes   BIGINT NOT NULL DEFAULT 0,
    staging_path    TEXT NULL,
    expires_at      TEXT NOT NULL,
    created_at      TEXT NOT NULL
);

-- ---------- Generic Software Packs, Profiles & Runbooks (ADR-0008) ----------

CREATE TABLE software_packs (
    id              TEXT PRIMARY KEY,
    slug            TEXT NOT NULL,                       -- ^[a-z0-9][a-z0-9-]{0,47}$
    name            TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    version         TEXT NOT NULL DEFAULT '1.0.0',
    category        TEXT NOT NULL DEFAULT 'general',
    source          TEXT NOT NULL DEFAULT 'ui',          -- 'ui' | 'imported' | 'gitops'
    manifest_json   JSONB NOT NULL,                      -- full validated PackManifest (zero secrets)
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
CREATE UNIQUE INDEX software_packs_slug_lower_idx ON software_packs (LOWER(slug));

CREATE TABLE pack_profiles (
    id                  TEXT PRIMARY KEY,
    pack_id             TEXT NOT NULL REFERENCES software_packs(id) ON DELETE RESTRICT,
    name                TEXT NOT NULL,
    params_json         JSONB NOT NULL DEFAULT '{}'::jsonb,
    help_overrides_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    os_overrides_json   JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);
CREATE UNIQUE INDEX pack_profiles_name_lower_idx ON pack_profiles (LOWER(name));
CREATE INDEX pack_profiles_pack_id_idx ON pack_profiles (pack_id);

CREATE TABLE pack_artifacts (
    id              TEXT PRIMARY KEY,
    pack_id         TEXT NOT NULL REFERENCES software_packs(id) ON DELETE CASCADE,
    profile_id      TEXT NULL REFERENCES pack_profiles(id) ON DELETE CASCADE,
    os              TEXT NOT NULL,                       -- 'windows' | 'linux' | 'mac_os'
    source          TEXT NOT NULL,                       -- 'download' | 'upload'
    file_name       TEXT NOT NULL,
    sha256          TEXT NOT NULL,                       -- lowercase hex SHA-256
    size_bytes      BIGINT NOT NULL,
    download_url    TEXT NULL,
    fetched_at      TEXT NOT NULL,
    created_at      TEXT NOT NULL
);
CREATE INDEX pack_artifacts_sha256_idx ON pack_artifacts (sha256);
CREATE UNIQUE INDEX pack_artifacts_pack_default_os_idx ON pack_artifacts (pack_id, os) WHERE profile_id IS NULL;
CREATE UNIQUE INDEX pack_artifacts_profile_os_idx ON pack_artifacts (profile_id, os) WHERE profile_id IS NOT NULL;

CREATE TABLE pack_profile_secrets (
    profile_id      TEXT NOT NULL REFERENCES pack_profiles(id) ON DELETE CASCADE,
    param_key       TEXT NOT NULL,
    ciphertext      TEXT NOT NULL,                       -- SecretBox v1 AEAD
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (profile_id, param_key)
);

CREATE TABLE machine_packs (
    machine_id        TEXT NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    pack_id           TEXT NOT NULL REFERENCES software_packs(id) ON DELETE RESTRICT,
    profile_id        TEXT NULL REFERENCES pack_profiles(id) ON DELETE SET NULL,
    state             TEXT NOT NULL DEFAULT 'not_installed',
    healthy           BOOLEAN NOT NULL DEFAULT FALSE,
    deferred_start    BOOLEAN NOT NULL DEFAULT FALSE,
    version           TEXT NULL,
    summary           TEXT NULL,
    health_json       JSONB NULL,
    options_json      JSONB NOT NULL DEFAULT '{}'::jsonb,
    installed_at      TEXT NULL,
    checked_at        TEXT NULL,
    logs_job_id       TEXT NULL,
    logs_collected_at TEXT NULL,
    logs_size_bytes   BIGINT NULL,
    updated_at        TEXT NOT NULL,
    PRIMARY KEY (machine_id, pack_id)
);
CREATE INDEX machine_packs_profile_id_idx ON machine_packs (profile_id);

CREATE TABLE machine_pack_steps (
    machine_id      TEXT NOT NULL,
    pack_id         TEXT NOT NULL,
    step_index      INTEGER NOT NULL,
    done_by         TEXT NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    done_at         TEXT NOT NULL,
    PRIMARY KEY (machine_id, pack_id, step_index),
    FOREIGN KEY (machine_id, pack_id) REFERENCES machine_packs(machine_id, pack_id) ON DELETE CASCADE
);

CREATE TABLE runbook_scripts (
    id              TEXT PRIMARY KEY,
    slug            TEXT NOT NULL,                       -- ^[a-z0-9][a-z0-9-]{0,47}$
    name            TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    category        TEXT NOT NULL DEFAULT 'general',
    source          TEXT NOT NULL DEFAULT 'ui',          -- 'ui' | 'imported' | 'gitops'
    manifest_json   JSONB NOT NULL,                      -- full validated RunbookManifest (zero secrets)
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
);
CREATE UNIQUE INDEX runbook_scripts_slug_lower_idx ON runbook_scripts (LOWER(slug));

CREATE TABLE runbook_secrets (
    script_id       TEXT NOT NULL REFERENCES runbook_scripts(id) ON DELETE CASCADE,
    param_key       TEXT NOT NULL,
    ciphertext      TEXT NOT NULL,                       -- SecretBox v1 AEAD
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (script_id, param_key)
);

-- ---------- TEMP(wave-1b): Legacy agent/* bridge tables ----------
-- TEMP(wave-1b): drop when ADR-0008 packs replaces agent/*

CREATE TABLE agent_profiles (
    id            TEXT PRIMARY KEY NOT NULL,
    name          TEXT NOT NULL,
    tenant        TEXT NOT NULL,
    code_sealed   TEXT NOT NULL,
    methods_json  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    updated_by    TEXT NULL,
    device_group  TEXT NULL,
    proxy         TEXT NULL,
    proxy_test_ip TEXT NULL
);
CREATE UNIQUE INDEX agent_profiles_name_lower_idx ON agent_profiles (LOWER(name));

CREATE TABLE machine_agent (
    machine_id    TEXT PRIMARY KEY NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    message       TEXT NULL,
    service       TEXT NULL,
    checked_at    TEXT NULL,
    logs_job_id   TEXT NULL,
    logs_bytes    BIGINT NULL,
    logs_at       TEXT NULL,
    start_on_boot BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE TABLE machine_agent_steps (
    machine_id   TEXT NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    step_index   BIGINT NOT NULL,
    done_by      TEXT NOT NULL,
    done_at      TEXT NOT NULL,
    PRIMARY KEY (machine_id, step_index)
);
