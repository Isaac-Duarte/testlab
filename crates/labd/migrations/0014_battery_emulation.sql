-- Persist virtual ACPI battery and AC adapter configuration per machine.

ALTER TABLE machines
    ADD COLUMN IF NOT EXISTS battery_json JSONB;
