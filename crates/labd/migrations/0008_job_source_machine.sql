-- Persist `source_machine_id` on jobs (e.g. `clone` jobs) so source machine activity
-- lists and diagnostics show active and historical clones forked from that machine.
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS source_machine_id UUID NULL;

CREATE INDEX IF NOT EXISTS jobs_source_machine
    ON jobs (source_machine_id, created_at DESC, id DESC)
    WHERE source_machine_id IS NOT NULL;
