-- ControlUp agent profiles, per-machine agent state, and encrypted secrets at rest.

-- Agent profiles (ADR-0002 #5, #6, #13). `code_sealed` is the registration code encrypted
-- with labd's key file (see src/secrets.rs); it is never stored or returned in plain text.
-- `device_group`, `proxy` (host:port) and `proxy_test_ip` (Linux -x only) are optional
-- ControlUp install properties; not secret, but shown to admins only.
-- `methods_json`: per OS ({"windows": {...}, "linux": ..., "chrome_os": ..., "mac_os": ...})
-- the install method (automatic | guided | off), the uploaded installer, the silent-install
-- command template and the guided steps.
CREATE TABLE agent_profiles (
    id            TEXT PRIMARY KEY NOT NULL,
    name          TEXT NOT NULL UNIQUE COLLATE NOCASE,
    tenant        TEXT NOT NULL,
    code_sealed   TEXT NOT NULL,
    methods_json  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    updated_by    TEXT,
    device_group  TEXT,
    proxy         TEXT,
    proxy_test_ip TEXT
);

-- Where the agent stands on each machine: not_installed | installing | installed | failed.
ALTER TABLE machines ADD COLUMN agent_state TEXT NOT NULL DEFAULT 'not_installed';
UPDATE machines SET agent_state = 'installed' WHERE agent_installed = 1;
ALTER TABLE machines ADD COLUMN agent_version TEXT;

-- Details of the last agent install/uninstall/check, and the newest collected logs.
CREATE TABLE machine_agent (
    machine_id    TEXT PRIMARY KEY NOT NULL REFERENCES machines (id) ON DELETE CASCADE,
    message       TEXT,
    service       TEXT,
    checked_at    TEXT,
    logs_job_id   TEXT,
    logs_bytes    INTEGER,
    logs_at       TEXT
);

-- Guided install checklist: which steps are ticked on which machine.
CREATE TABLE machine_agent_steps (
    machine_id   TEXT NOT NULL REFERENCES machines (id) ON DELETE CASCADE,
    step_index   INTEGER NOT NULL,
    done_by      TEXT NOT NULL,
    done_at      TEXT NOT NULL,
    PRIMARY KEY (machine_id, step_index)
);

-- The agent state when a snapshot was taken, so going back to it restores the state.
ALTER TABLE snapshot_meta ADD COLUMN agent_state TEXT;

-- Guest passwords are encrypted at rest. Legacy rows written before encryption hold
-- plain text (password_sealed = 0); labd seals them at startup, before serving requests.
ALTER TABLE machine_guest ADD COLUMN password_sealed INTEGER NOT NULL DEFAULT 0;
