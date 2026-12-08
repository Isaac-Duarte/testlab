-- WP-17: each labd has a stable instance id, stamped into the Testlab metadata of every
-- libvirt domain it defines, so several labds sharing one host (production and dev
-- instances) only adopt and act on their own machines. One row, created on first start
-- (db::instance_id) and never changed.
CREATE TABLE labd_instance (
    id           INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
    instance_id  TEXT NOT NULL,
    created_at   TEXT NOT NULL
);
