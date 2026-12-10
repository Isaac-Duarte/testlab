-- Default idle action setting for VM hibernation (managedSave) and hibernate-on-idle.
--
-- `lifecycle.idle_action` defaults to `"stop"` for backwards compatibility; admins can
-- switch it to `"hibernate"` via `PATCH /api/host/lifecycle`.
INSERT OR IGNORE INTO settings (key, value_json, updated_at) VALUES
    ('lifecycle.idle_action', '"stop"', '1970-01-01T00:00:00.000000Z');
