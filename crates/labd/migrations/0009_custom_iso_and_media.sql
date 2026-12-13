-- Custom ISOs, machine hardware configuration, ISO-boot tracking, attached optical media,
-- and raw base-image boot mode.

-- 1. Scope custom image name uniqueness per kind (allowing e.g. both an ISO and a saved base
--    image named "Debian 13") while keeping case-insensitive uniqueness within each kind.
DROP INDEX IF EXISTS images_custom_name_lower_idx;

CREATE UNIQUE INDEX IF NOT EXISTS images_custom_kind_name_lower_idx
    ON images (kind, LOWER(name))
    WHERE custom = TRUE;

-- 2. Custom base-image boot mode ('generalized' | 'raw') and inherited KVM hardware config.
ALTER TABLE images
    ADD COLUMN IF NOT EXISTS boot_mode TEXT NOT NULL DEFAULT 'generalized'
        CHECK (boot_mode IN ('generalized', 'raw')),
    ADD COLUMN IF NOT EXISTS hardware_json JSONB NULL;

-- 3. Machine ISO-boot indicator, linked-clone base image reference (tracks used_by even for
--    raw base images without machine_guest rows), and persisted KVM hardware configuration.
ALTER TABLE machines
    ADD COLUMN IF NOT EXISTS iso_boot BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS base_image_id UUID NULL,
    ADD COLUMN IF NOT EXISTS hardware_json JSONB NULL;

CREATE INDEX IF NOT EXISTS machines_base_image_idx
    ON machines (base_image_id)
    WHERE base_image_id IS NOT NULL;

-- Backfill machines.base_image_id from existing machine_guest records.
UPDATE machines m
SET base_image_id = g.image_id
FROM machine_guest g
WHERE g.machine_id = m.id
  AND g.image_id IS NOT NULL
  AND m.base_image_id IS NULL;

-- 4. Currently mounted library optical media (CD-ROM) per machine.
--    ON DELETE RESTRICT guarantees an ISO cannot be deleted while mounted on any machine.
CREATE TABLE IF NOT EXISTS machine_media (
    machine_id  UUID NOT NULL REFERENCES machines(id) ON DELETE CASCADE,
    target_dev  TEXT NOT NULL,
    image_id    UUID NOT NULL REFERENCES images(id) ON DELETE RESTRICT,
    boot_order  INTEGER NULL,
    attached_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (machine_id, target_dev)
);

CREATE INDEX IF NOT EXISTS machine_media_image_idx
    ON machine_media (image_id);
