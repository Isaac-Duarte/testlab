-- CUA Human-in-the-Loop (HITL) approval gates and intent-annotated trajectory events.
--
-- Uses native PostgreSQL 17 UUID, TIMESTAMPTZ, and JSONB types matching 0003_native_pg_types.sql.

CREATE TABLE hitl_approvals (
    id              UUID        PRIMARY KEY NOT NULL,
    machine_id      UUID        NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    status          TEXT        NOT NULL DEFAULT 'pending',
    reason          TEXT        NOT NULL,
    action_summary  TEXT        NULL,
    requested_by    TEXT        NOT NULL,
    resolved_by     TEXT        NULL,
    resolution_note TEXT        NULL,
    created_at      TIMESTAMPTZ NOT NULL,
    resolved_at     TIMESTAMPTZ NULL,
    CONSTRAINT hitl_approvals_status_check
        CHECK (status IN ('pending', 'approved', 'denied', 'expired'))
);

CREATE INDEX hitl_approvals_machine_created
    ON hitl_approvals (machine_id, created_at DESC);

CREATE INDEX hitl_approvals_machine_pending
    ON hitl_approvals (machine_id)
    WHERE status = 'pending';

CREATE TABLE cua_trajectory_events (
    id             BIGSERIAL   PRIMARY KEY,
    machine_id     UUID        NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    recording_id   UUID        NULL REFERENCES console_recordings(id) ON DELETE CASCADE,
    seq            BIGINT      NOT NULL,
    ts_ms          BIGINT      NOT NULL,
    guac_offset_ms BIGINT      NULL,
    actor          TEXT        NOT NULL,
    tool           TEXT        NOT NULL,
    intent         TEXT        NULL,
    args_redacted  JSONB       NOT NULL DEFAULT '{}'::jsonb,
    settled        BOOLEAN     NULL,
    changed_ratio  REAL        NULL,
    pre_hash       TEXT        NULL,
    post_hash      TEXT        NULL,
    error          TEXT        NULL,
    created_at     TIMESTAMPTZ NOT NULL
);

CREATE INDEX cua_trajectory_events_recording_seq
    ON cua_trajectory_events (recording_id, seq ASC)
    WHERE recording_id IS NOT NULL;

CREATE INDEX cua_trajectory_events_machine_id
    ON cua_trajectory_events (machine_id, id DESC);
