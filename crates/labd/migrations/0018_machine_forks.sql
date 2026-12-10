-- Provenance for machines forked/cloned from another machine or snapshot.
-- Nullable so existing machines are unaffected, and no foreign-key cascade so
-- deleting the source machine never affects or blocks deleting independent forks.
ALTER TABLE machines ADD COLUMN forked_from_machine_id TEXT;
ALTER TABLE machines ADD COLUMN forked_from_machine_name TEXT;
ALTER TABLE machines ADD COLUMN forked_from_snapshot TEXT;
