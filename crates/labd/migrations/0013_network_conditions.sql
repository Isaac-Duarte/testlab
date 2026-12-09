-- Per-machine network conditions and error state (ADR-0005).
--
-- machines.network_condition: the condition as JSON (lab_core::NetworkCondition); NULL =
--   normal. Applied again by labd whenever the machine starts, restarts, goes back to a
--   snapshot or is restored; the row (and so the condition) goes away with the machine.
-- machines.network_error: why labd couldn't apply it the last time it tried; NULL = fine.
ALTER TABLE machines ADD COLUMN network_condition TEXT;
ALTER TABLE machines ADD COLUMN network_error TEXT;
