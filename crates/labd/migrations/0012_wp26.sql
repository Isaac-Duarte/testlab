-- WP-26: how long jobs really took on this host, for estimates (median of recent runs).
CREATE TABLE job_timings (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL,  -- what was timed: create, build, snapshot, make_image
    key         TEXT NOT NULL,  -- catalog id (OS variant)
    seconds     INTEGER NOT NULL,
    finished_at TEXT NOT NULL
);
CREATE INDEX job_timings_kind_key ON job_timings (kind, key, id);
