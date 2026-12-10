-- Recorded Guacamole console sessions (.guac files stored under <data_dir>/recordings/).
-- Deleting a machine removes its recording rows via ON DELETE CASCADE (labd also deletes
-- the underlying .guac files on disk during machine deletion).

CREATE TABLE console_recordings (
    id            TEXT PRIMARY KEY NOT NULL,
    machine_id    TEXT NOT NULL REFERENCES machines (id) ON DELETE CASCADE,
    machine_name  TEXT NOT NULL,
    started_by    TEXT NOT NULL,
    started_at    TEXT NOT NULL,
    ended_at      TEXT,
    duration_secs INTEGER,
    size_bytes    INTEGER NOT NULL DEFAULT 0,
    protocol      TEXT NOT NULL,
    file_path     TEXT NOT NULL,
    capped        INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX console_recordings_machine ON console_recordings (machine_id, started_at DESC);
