-- WP-08/WP-09: image library and per-machine guest details.
-- (Numbered 0003 so it can't collide with a parallel 0002 migration.)

CREATE TABLE images (
    id          TEXT PRIMARY KEY NOT NULL,
    catalog_id  TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('iso', 'golden')),
    name        TEXT NOT NULL,
    path        TEXT NOT NULL,
    managed     INTEGER NOT NULL,                 -- 1 = file is Testlab's (deleted with the row)
    state       TEXT NOT NULL CHECK (state IN ('pending', 'ready', 'failed')),
    size_bytes  INTEGER,
    sha256      TEXT,
    source_url  TEXT,
    built_from  TEXT,                             -- golden: the ISO image it was built from
    job_id      TEXT,
    error       TEXT,
    created_at  TEXT NOT NULL
);
CREATE INDEX images_catalog ON images (catalog_id, kind, state);

-- What a machine was cloned from, and the local account inside it.
-- The password is a secret: only the owner and admins may read it (never logged).
CREATE TABLE machine_guest (
    machine_id  TEXT PRIMARY KEY NOT NULL REFERENCES machines (id) ON DELETE CASCADE,
    image_id    TEXT,                             -- golden image (no FK: checked by labd)
    hostname    TEXT NOT NULL,
    username    TEXT NOT NULL,
    password    TEXT NOT NULL,
    seed_path   TEXT,                             -- per-machine first-boot disc
    created_at  TEXT NOT NULL
);
CREATE INDEX machine_guest_image ON machine_guest (image_id);
