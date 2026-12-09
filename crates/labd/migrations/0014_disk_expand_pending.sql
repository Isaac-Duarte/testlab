-- Remember when a machine's virtual disk grew while stopped (or when guest
-- expansion couldn't run yet) so the guest partition/filesystem is expanded on
-- the next start.
ALTER TABLE machines ADD COLUMN disk_expand_pending INTEGER NOT NULL DEFAULT 0;
