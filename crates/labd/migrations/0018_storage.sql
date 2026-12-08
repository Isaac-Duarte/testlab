-- WP-18: archived machines. (Numbered after the work package so parallel migrations
-- can't collide.) A machine with a row here has state 'archived': its VM and disk are
-- gone, and `path` (inside archive_dir) holds the flattened copy and its manifest.json.

CREATE TABLE machine_archives (
    machine_id      TEXT PRIMARY KEY NOT NULL REFERENCES machines (id) ON DELETE CASCADE,
    path            TEXT NOT NULL,
    size_bytes      INTEGER NOT NULL,
    archived_at     TEXT NOT NULL,
    snapshots_json  TEXT NOT NULL DEFAULT '[]'
);
