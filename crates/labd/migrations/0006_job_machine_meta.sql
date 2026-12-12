-- Snapshot machine name and imported flag onto jobs so API-token `machine_prefix` and
-- imported-VM isolation stay enforceable after a machine is deleted.
ALTER TABLE jobs
    ADD COLUMN IF NOT EXISTS machine_name TEXT,
    ADD COLUMN IF NOT EXISTS machine_imported BOOLEAN NOT NULL DEFAULT FALSE;

UPDATE jobs j
SET machine_name = m.name,
    machine_imported = m.imported
FROM machines m
WHERE j.machine_id = m.id
  AND j.machine_name IS NULL;
