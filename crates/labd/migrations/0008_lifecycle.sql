-- WP-22: machine expiry and idle auto-stop. (Numbered 0008, not 0007: another work package
-- adds a 0007 migration for base images; the two don't depend on each other.)
--
-- keep_running:      the owner's/admin's opt-out of idle auto-stop.
-- last_activity_at:  last API action on it, console session end, or job end (idle clock).
-- expires_set_at:    when expires_at was last set (expiry never acts on a fresh date).
-- expiry_warned_at:  when the "deletes itself soon" warning was given (once per date).
ALTER TABLE machines ADD COLUMN keep_running INTEGER NOT NULL DEFAULT 0;
ALTER TABLE machines ADD COLUMN last_activity_at TEXT;
ALTER TABLE machines ADD COLUMN expires_set_at TEXT;
ALTER TABLE machines ADD COLUMN expiry_warned_at TEXT;
