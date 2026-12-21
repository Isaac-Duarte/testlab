-- Persist virtual thermal sensor configuration and readings per machine.

ALTER TABLE machines
    ADD COLUMN thermal_config JSONB NULL;
