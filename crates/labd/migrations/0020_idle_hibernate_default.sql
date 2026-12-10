-- Make VM hibernation the default idle action for untouched installations.
--
-- Migration 0016 seeded `lifecycle.idle_action` as `"stop"` with epoch `updated_at` and NULL
-- `updated_by`. Upgrade that untouched default row to `"hibernate"`, while preserving any
-- explicit admin choice (which records a real `updated_at` and/or `updated_by`).
UPDATE settings
SET value_json = '"hibernate"'
WHERE key = 'lifecycle.idle_action'
  AND value_json = '"stop"'
  AND updated_at = '1970-01-01T00:00:00.000000Z'
  AND updated_by IS NULL;

INSERT OR IGNORE INTO settings (key, value_json, updated_at) VALUES
    ('lifecycle.idle_action', '"hibernate"', '1970-01-01T00:00:00.000000Z');
