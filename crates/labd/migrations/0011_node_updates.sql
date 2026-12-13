-- Automatic worker node updates, fleet rollouts, and controller-hosted signed releases.

-- Allow autonomous system-initiated jobs (e.g. policy-driven UpdateNode) to have user_id = NULL.
ALTER TABLE jobs ALTER COLUMN user_id DROP NOT NULL;

-- Per-node update metadata, override policy, hold reason, and last update outcome.
ALTER TABLE nodes ADD COLUMN target_triple TEXT NOT NULL DEFAULT '';
ALTER TABLE nodes ADD COLUMN update_policy TEXT NOT NULL DEFAULT 'inherit'
    CHECK (update_policy IN ('inherit', 'auto', 'manual', 'pinned'));
ALTER TABLE nodes ADD COLUMN update_hold_reason TEXT NULL;
ALTER TABLE nodes ADD COLUMN last_update_at TIMESTAMPTZ NULL;
ALTER TABLE nodes ADD COLUMN last_update_error_json JSONB NULL;

-- Multi-node rolling fleet updates (at most one active running/paused rollout at a time).
CREATE TABLE node_rollouts (
    id                      UUID PRIMARY KEY,
    state                   TEXT NOT NULL
                            CHECK (state IN ('running', 'paused', 'completed', 'cancelled')),
    trigger                 TEXT NOT NULL
                            CHECK (trigger IN ('manual', 'auto')),
    target_version          TEXT NOT NULL,
    drain_mode              TEXT NOT NULL
                            CHECK (drain_mode IN ('auto', 'quiesce', 'wait_idle', 'hibernate_vms', 'stop_vms')),
    max_concurrent          INTEGER NOT NULL DEFAULT 1,
    pause_on_failure        BOOLEAN NOT NULL DEFAULT TRUE,
    node_ids_json           JSONB NOT NULL,
    completed_node_ids_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    skipped_node_ids_json   JSONB NOT NULL DEFAULT '[]'::jsonb,
    failed_node_id          TEXT NULL REFERENCES nodes(id) ON DELETE SET NULL,
    pause_reason            TEXT NULL,
    last_error_json         JSONB NULL,
    created_by              UUID NULL REFERENCES users(id) ON DELETE SET NULL,
    created_at              TIMESTAMPTZ NOT NULL,
    updated_at              TIMESTAMPTZ NOT NULL,
    finished_at             TIMESTAMPTZ NULL
);

CREATE UNIQUE INDEX node_rollouts_single_active
    ON node_rollouts ((1))
    WHERE state IN ('running', 'paused');

-- Per-node update execution records (at most one active update per node at a time).
CREATE TABLE node_updates (
    id                          UUID PRIMARY KEY,
    node_id                     TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    rollout_id                  UUID NULL REFERENCES node_rollouts(id) ON DELETE SET NULL,
    job_id                      UUID NULL REFERENCES jobs(id) ON DELETE SET NULL,
    trigger                     TEXT NOT NULL
                                CHECK (trigger IN ('manual', 'auto', 'rollout')),
    state                       TEXT NOT NULL
                                CHECK (state IN (
                                    'queued', 'staging', 'draining', 'quiescing',
                                    'applying', 'restarting', 'verifying',
                                    'succeeded', 'failed', 'rolled_back', 'cancelled'
                                )),
    from_version                TEXT NULL,
    to_version                  TEXT NOT NULL,
    drain_mode                  TEXT NOT NULL
                                CHECK (drain_mode IN ('auto', 'quiesce', 'wait_idle', 'hibernate_vms', 'stop_vms')),
    pre_update_draining         BOOLEAN NOT NULL,
    pre_boot_id                 TEXT NULL,
    staged_sha256               TEXT NULL,
    hibernated_machine_ids_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    error_json                  JSONB NULL,
    started_at                  TIMESTAMPTZ NOT NULL,
    updated_at                  TIMESTAMPTZ NOT NULL,
    finished_at                 TIMESTAMPTZ NULL
);

CREATE UNIQUE INDEX node_updates_one_active_per_node
    ON node_updates (node_id)
    WHERE state IN ('queued', 'staging', 'draining', 'quiescing', 'applying', 'restarting', 'verifying');

CREATE INDEX node_updates_node_started
    ON node_updates (node_id, started_at DESC);

-- Controller-hosted signed lab-node release metadata (zero GitHub CI required).
CREATE TABLE node_releases (
    version       TEXT NOT NULL,
    target_triple TEXT NOT NULL,
    filename      TEXT NOT NULL,
    sha256        TEXT NOT NULL,
    size_bytes    BIGINT NOT NULL,
    object_key    TEXT NOT NULL,
    uploaded_by   UUID NULL REFERENCES users(id) ON DELETE SET NULL,
    uploaded_at   TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (version, target_triple)
);
