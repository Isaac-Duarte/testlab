-- Machine, snapshot, and job metadata, job logs, and setting author tracking.

-- When `state` last changed. Existing rows start from their creation time.
ALTER TABLE machines ADD COLUMN state_changed_at TEXT;
UPDATE machines SET state_changed_at = created_at WHERE state_changed_at IS NULL;
-- Host bytes the machine's own disks take (best effort, refreshed by the reconciler).
ALTER TABLE machines ADD COLUMN disk_used_bytes INTEGER;

-- Jobs that report steps: the plan (JSON array of labels) and where they are in it.
ALTER TABLE jobs ADD COLUMN steps_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE jobs ADD COLUMN step_index INTEGER;
ALTER TABLE jobs ADD COLUMN step_label TEXT;

-- What a job reported, line by line (capped per job by labd).
CREATE TABLE job_log (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id   TEXT NOT NULL,                            -- no FK, like jobs.machine_id
    at       TEXT NOT NULL,
    message  TEXT NOT NULL
);
CREATE INDEX job_log_job ON job_log (job_id, id);

-- Who took a snapshot through Testlab (the backend only knows name/description/time).
CREATE TABLE snapshot_meta (
    machine_id  TEXT NOT NULL,
    name        TEXT NOT NULL,
    created_by  TEXT NOT NULL,                         -- login
    created_at  TEXT NOT NULL,
    PRIMARY KEY (machine_id, name)
);

-- Login of the admin who last saved a setting (NULL for built-in defaults).
ALTER TABLE settings ADD COLUMN updated_by TEXT;
