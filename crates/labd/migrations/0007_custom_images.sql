-- WP-21: base images made from machines ("custom" images, ADR-0004), and agents installed
-- to start on the machine's next boot.

-- A custom image is an `images` row with kind 'golden' and custom = 1. `catalog_id` is the
-- catalog OS it is based on; catalog lookups (`find_image`) skip custom rows.
ALTER TABLE images ADD COLUMN custom INTEGER NOT NULL DEFAULT 0;
ALTER TABLE images ADD COLUMN description TEXT;
ALTER TABLE images ADD COLUMN os TEXT;
ALTER TABLE images ADD COLUMN created_by TEXT;              -- users.id (no FK: users stay)
ALTER TABLE images ADD COLUMN source_machine_id TEXT;       -- may be deleted since
ALTER TABLE images ADD COLUMN source_machine_name TEXT;
ALTER TABLE images ADD COLUMN disk_gib INTEGER;
ALTER TABLE images ADD COLUMN agent_profile_id TEXT;        -- ControlUp agent in the image
ALTER TABLE images ADD COLUMN agent_version TEXT;

-- Installed with "Start on first boot" (ONLYSTARTONBOOT=1) and not restarted since.
ALTER TABLE machine_agent ADD COLUMN start_on_boot INTEGER NOT NULL DEFAULT 0;
