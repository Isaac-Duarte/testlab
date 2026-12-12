-- Database integrity constraints and hot-path indexes:
-- 1. Enforce case-insensitive machine name uniqueness per owner (`machines (owner_id, LOWER(name))`).
-- 2. Enforce case-insensitive custom image name uniqueness (`images (LOWER(name)) WHERE custom = TRUE`).
-- 3. Remove any orphaned `snapshot_meta` rows and add FK `REFERENCES machines(id) ON DELETE CASCADE`.
-- 4. Guard `api_tokens.allowed_secret_refs` against NULL array elements.
-- 5. Add missing hot-path indexes (`machine_packs(pack_id)`, `images(sha256)`, `images(built_from)`,
--    and `upload_sessions(expires_at)`).

ALTER TABLE machines
    DROP CONSTRAINT IF EXISTS machines_owner_id_name_key;

CREATE UNIQUE INDEX IF NOT EXISTS machines_owner_name_lower_idx
    ON machines (owner_id, LOWER(name));

CREATE UNIQUE INDEX IF NOT EXISTS images_custom_name_lower_idx
    ON images (LOWER(name))
    WHERE custom = TRUE;

DELETE FROM snapshot_meta s
WHERE NOT EXISTS (SELECT 1 FROM machines m WHERE m.id = s.machine_id);

ALTER TABLE snapshot_meta
    ADD CONSTRAINT snapshot_meta_machine_id_fkey
    FOREIGN KEY (machine_id) REFERENCES machines(id) ON DELETE CASCADE;

ALTER TABLE api_tokens
    ADD CONSTRAINT api_tokens_allowed_secret_refs_no_nulls
    CHECK (allowed_secret_refs IS NULL OR array_position(allowed_secret_refs, NULL) IS NULL);

CREATE INDEX IF NOT EXISTS machine_packs_pack_id_idx
    ON machine_packs (pack_id);

CREATE INDEX IF NOT EXISTS images_sha256_lower_idx
    ON images (LOWER(sha256))
    WHERE sha256 IS NOT NULL;

CREATE INDEX IF NOT EXISTS images_built_from_idx
    ON images (built_from)
    WHERE built_from IS NOT NULL;

CREATE INDEX IF NOT EXISTS upload_sessions_expires_at_idx
    ON upload_sessions (expires_at);
