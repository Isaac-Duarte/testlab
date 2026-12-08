-- labd schema v1. Ids are UUID strings, timestamps are fixed-width UTC strings
-- ("YYYY-MM-DDTHH:MM:SS.ffffffZ") so they sort lexicographically. Enum columns hold the
-- snake_case serde names of the lab-core types.

CREATE TABLE users (
    id                    TEXT PRIMARY KEY NOT NULL,
    login                 TEXT NOT NULL UNIQUE,          -- Tailscale LoginName, lowercased
    display_name          TEXT NOT NULL,
    role                  TEXT NOT NULL CHECK (role IN ('admin', 'member')),
    quota_max_vcpus       INTEGER NOT NULL,
    quota_max_memory_mib  INTEGER NOT NULL,
    quota_max_disk_gib    INTEGER NOT NULL,
    quota_max_running     INTEGER NOT NULL,
    created_at            TEXT NOT NULL,
    last_seen_at          TEXT NOT NULL
);

CREATE TABLE machines (
    id                TEXT PRIMARY KEY NOT NULL,
    name              TEXT NOT NULL,
    owner_id          TEXT NOT NULL REFERENCES users (id),
    os                TEXT NOT NULL,
    os_variant        TEXT NOT NULL,
    provider          TEXT NOT NULL,
    backend_ref       TEXT NOT NULL,
    state             TEXT NOT NULL,
    vcpus             INTEGER NOT NULL,
    memory_mib        INTEGER NOT NULL,
    disk_gib          INTEGER NOT NULL,
    gpu               INTEGER NOT NULL DEFAULT 0,
    agent_profile_id  TEXT,
    agent_installed   INTEGER NOT NULL DEFAULT 0,
    ip_address        TEXT,
    notes             TEXT NOT NULL DEFAULT '',
    shared            INTEGER NOT NULL DEFAULT 0,      -- visible (read-only) to every member
    imported          INTEGER NOT NULL DEFAULT 0,      -- adopted by the reconciler, not created by labd
    created_at        TEXT NOT NULL,
    expires_at        TEXT,
    UNIQUE (provider, backend_ref),
    UNIQUE (owner_id, name)
);
CREATE INDEX machines_owner ON machines (owner_id);

CREATE TABLE jobs (
    id           TEXT PRIMARY KEY NOT NULL,
    kind         TEXT NOT NULL,
    state        TEXT NOT NULL,
    machine_id   TEXT,                                 -- no FK: job history outlives deleted machines
    user_id      TEXT NOT NULL REFERENCES users (id),
    message      TEXT NOT NULL DEFAULT '',
    progress     REAL,
    eta_seconds  INTEGER,
    error_json   TEXT,                                 -- lab_core::ApiError as JSON
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL
);
CREATE INDEX jobs_machine ON jobs (machine_id, created_at);
CREATE INDEX jobs_state ON jobs (state);

CREATE TABLE audit_log (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    at           TEXT NOT NULL,
    user_id      TEXT,                                 -- NULL for system actions (reconciler)
    user_login   TEXT NOT NULL,
    action       TEXT NOT NULL,                        -- e.g. machine.create, user.update
    target_kind  TEXT NOT NULL,                        -- machine | job | user
    target_id    TEXT,
    detail_json  TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX audit_at ON audit_log (at);

CREATE TABLE settings (
    key         TEXT PRIMARY KEY NOT NULL,
    value_json  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

INSERT INTO settings (key, value_json, updated_at) VALUES
    ('default_quota',
     '{"max_vcpus":16,"max_memory_mib":32768,"max_disk_gib":400,"max_running":3}',
     '1970-01-01T00:00:00.000000Z');
