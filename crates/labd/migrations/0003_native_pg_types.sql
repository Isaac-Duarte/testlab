-- Convert SQLite-era TEXT UUID, RFC 3339 timestamp, and JSON columns to native
-- PostgreSQL 17 UUID, TIMESTAMPTZ, and JSONB types.
--
-- Keeps 0001_initial.sql and 0002_image_build_inputs.sql untouched so sqlx
-- migration checksums stay intact on existing deployments.

-- ---------- 1. Drop foreign keys referencing UUID columns ----------

ALTER TABLE user_sessions            DROP CONSTRAINT user_sessions_user_id_fkey;
ALTER TABLE user_invites             DROP CONSTRAINT user_invites_created_by_fkey;
ALTER TABLE user_totp_recovery_codes DROP CONSTRAINT user_totp_recovery_codes_user_id_fkey;
ALTER TABLE api_tokens               DROP CONSTRAINT api_tokens_user_id_fkey;
ALTER TABLE user_tours               DROP CONSTRAINT user_tours_user_id_fkey;
ALTER TABLE node_join_tokens         DROP CONSTRAINT node_join_tokens_created_by_fkey;
ALTER TABLE machines                 DROP CONSTRAINT machines_owner_id_fkey;
ALTER TABLE machine_guest            DROP CONSTRAINT machine_guest_machine_id_fkey;
ALTER TABLE machine_archives         DROP CONSTRAINT machine_archives_machine_id_fkey;
ALTER TABLE console_recordings       DROP CONSTRAINT console_recordings_machine_id_fkey;
ALTER TABLE jobs                     DROP CONSTRAINT jobs_user_id_fkey;
ALTER TABLE upload_sessions          DROP CONSTRAINT upload_sessions_user_id_fkey;
ALTER TABLE upload_sessions          DROP CONSTRAINT upload_sessions_job_id_fkey;
ALTER TABLE image_build_inputs       DROP CONSTRAINT image_build_inputs_image_id_fkey;
ALTER TABLE pack_profiles            DROP CONSTRAINT pack_profiles_pack_id_fkey;
ALTER TABLE pack_artifacts           DROP CONSTRAINT pack_artifacts_pack_id_fkey;
ALTER TABLE pack_artifacts           DROP CONSTRAINT pack_artifacts_profile_id_fkey;
ALTER TABLE pack_profile_secrets     DROP CONSTRAINT pack_profile_secrets_profile_id_fkey;
ALTER TABLE machine_packs            DROP CONSTRAINT machine_packs_machine_id_fkey;
ALTER TABLE machine_packs            DROP CONSTRAINT machine_packs_pack_id_fkey;
ALTER TABLE machine_packs            DROP CONSTRAINT machine_packs_profile_id_fkey;
ALTER TABLE machine_pack_steps       DROP CONSTRAINT machine_pack_steps_done_by_fkey;
ALTER TABLE machine_pack_steps       DROP CONSTRAINT machine_pack_steps_machine_id_pack_id_fkey;
ALTER TABLE runbook_secrets          DROP CONSTRAINT runbook_secrets_script_id_fkey;

-- ---------- 2. Convert TEXT columns to UUID, TIMESTAMPTZ, and JSONB ----------

-- Users, Sessions, Invites, 2FA, API Tokens & Tours

ALTER TABLE users
    ALTER COLUMN id           TYPE UUID        USING id::uuid,
    ALTER COLUMN disabled_at  TYPE TIMESTAMPTZ USING NULLIF(disabled_at, '')::timestamptz,
    ALTER COLUMN created_at   TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN last_seen_at TYPE TIMESTAMPTZ USING last_seen_at::timestamptz;

ALTER TABLE user_sessions
    ALTER COLUMN id           TYPE UUID        USING id::uuid,
    ALTER COLUMN user_id      TYPE UUID        USING user_id::uuid,
    ALTER COLUMN created_at   TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN expires_at   TYPE TIMESTAMPTZ USING expires_at::timestamptz,
    ALTER COLUMN last_seen_at TYPE TIMESTAMPTZ USING last_seen_at::timestamptz,
    ALTER COLUMN revoked_at   TYPE TIMESTAMPTZ USING NULLIF(revoked_at, '')::timestamptz;

ALTER TABLE user_invites
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN created_by TYPE UUID        USING created_by::uuid,
    ALTER COLUMN expires_at TYPE TIMESTAMPTZ USING expires_at::timestamptz,
    ALTER COLUMN used_at    TYPE TIMESTAMPTZ USING NULLIF(used_at, '')::timestamptz,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz;

ALTER TABLE user_totp_recovery_codes
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN user_id    TYPE UUID        USING user_id::uuid,
    ALTER COLUMN used_at    TYPE TIMESTAMPTZ USING NULLIF(used_at, '')::timestamptz,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz;

ALTER TABLE api_tokens
    ALTER COLUMN id           TYPE UUID        USING id::uuid,
    ALTER COLUMN user_id      TYPE UUID        USING user_id::uuid,
    ALTER COLUMN scopes       TYPE JSONB       USING scopes::jsonb,
    ALTER COLUMN created_at   TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN expires_at   TYPE TIMESTAMPTZ USING NULLIF(expires_at, '')::timestamptz,
    ALTER COLUMN last_used_at TYPE TIMESTAMPTZ USING NULLIF(last_used_at, '')::timestamptz,
    ALTER COLUMN revoked_at   TYPE TIMESTAMPTZ USING NULLIF(revoked_at, '')::timestamptz;

ALTER TABLE user_tours
    ALTER COLUMN user_id TYPE UUID        USING user_id::uuid,
    ALTER COLUMN seen_at TYPE TIMESTAMPTZ USING seen_at::timestamptz;

-- Compute Nodes & Onboarding

ALTER TABLE nodes
    ALTER COLUMN labels_json       DROP DEFAULT,
    ALTER COLUMN capabilities_json DROP DEFAULT;

ALTER TABLE nodes
    ALTER COLUMN labels_json       TYPE JSONB       USING labels_json::jsonb,
    ALTER COLUMN capabilities_json TYPE JSONB       USING capabilities_json::jsonb,
    ALTER COLUMN last_seen_at      TYPE TIMESTAMPTZ USING NULLIF(last_seen_at, '')::timestamptz,
    ALTER COLUMN created_at        TYPE TIMESTAMPTZ USING created_at::timestamptz;

ALTER TABLE nodes
    ALTER COLUMN labels_json       SET DEFAULT '[]'::jsonb,
    ALTER COLUMN capabilities_json SET DEFAULT '{}'::jsonb;

ALTER TABLE node_join_tokens
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN created_by TYPE UUID        USING created_by::uuid,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN expires_at TYPE TIMESTAMPTZ USING expires_at::timestamptz,
    ALTER COLUMN used_at    TYPE TIMESTAMPTZ USING NULLIF(used_at, '')::timestamptz;

-- Machines, Guest Details, Snapshots, Archives & Recordings

ALTER TABLE machines
    ALTER COLUMN id                     TYPE UUID        USING id::uuid,
    ALTER COLUMN owner_id               TYPE UUID        USING owner_id::uuid,
    ALTER COLUMN created_at             TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN expires_at             TYPE TIMESTAMPTZ USING NULLIF(expires_at, '')::timestamptz,
    ALTER COLUMN state_changed_at       TYPE TIMESTAMPTZ USING state_changed_at::timestamptz,
    ALTER COLUMN last_activity_at       TYPE TIMESTAMPTZ USING NULLIF(last_activity_at, '')::timestamptz,
    ALTER COLUMN expires_set_at         TYPE TIMESTAMPTZ USING NULLIF(expires_set_at, '')::timestamptz,
    ALTER COLUMN expiry_warned_at       TYPE TIMESTAMPTZ USING NULLIF(expiry_warned_at, '')::timestamptz,
    ALTER COLUMN network_condition      TYPE JSONB       USING NULLIF(network_condition, '')::jsonb,
    ALTER COLUMN forked_from_machine_id TYPE UUID        USING NULLIF(forked_from_machine_id, '')::uuid;

ALTER TABLE machine_guest
    ALTER COLUMN machine_id TYPE UUID        USING machine_id::uuid,
    ALTER COLUMN image_id   TYPE UUID        USING NULLIF(image_id, '')::uuid,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz;

-- `machine_guest.seed_path` is intentionally retained: local/test providers write
-- controller-side seed ISOs under `seeds/` and rely on `seed_path` for cleanup
-- on machine deletion and storage migration, while remote Protocol v2 workers
-- stage in-memory `SeedSpec` payloads and leave `seed_path` NULL.
COMMENT ON COLUMN machine_guest.seed_path IS
    'Controller-local seed ISO path for local/test providers (cleaned up on machine delete); NULL for remote Protocol v2 workers which use in-memory SeedSpec.';

ALTER TABLE snapshot_meta
    ALTER COLUMN machine_id TYPE UUID        USING machine_id::uuid,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz;

ALTER TABLE machine_archives
    ALTER COLUMN snapshots_json DROP DEFAULT;

ALTER TABLE machine_archives
    ALTER COLUMN machine_id     TYPE UUID        USING machine_id::uuid,
    ALTER COLUMN archived_at    TYPE TIMESTAMPTZ USING archived_at::timestamptz,
    ALTER COLUMN snapshots_json TYPE JSONB       USING snapshots_json::jsonb;

ALTER TABLE machine_archives
    ALTER COLUMN snapshots_json SET DEFAULT '[]'::jsonb;

ALTER TABLE console_recordings
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN machine_id TYPE UUID        USING machine_id::uuid,
    ALTER COLUMN started_at TYPE TIMESTAMPTZ USING started_at::timestamptz,
    ALTER COLUMN ended_at   TYPE TIMESTAMPTZ USING NULLIF(ended_at, '')::timestamptz;

-- Jobs, Logs, Timings, Audit, Settings & Instance

ALTER TABLE jobs
    ALTER COLUMN steps_json DROP DEFAULT;

ALTER TABLE jobs
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN machine_id TYPE UUID        USING NULLIF(machine_id, '')::uuid,
    ALTER COLUMN user_id    TYPE UUID        USING user_id::uuid,
    ALTER COLUMN error_json TYPE JSONB       USING NULLIF(error_json, '')::jsonb,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at::timestamptz,
    ALTER COLUMN steps_json TYPE JSONB       USING steps_json::jsonb;

ALTER TABLE jobs
    ALTER COLUMN steps_json SET DEFAULT '[]'::jsonb;

ALTER TABLE job_log
    ALTER COLUMN job_id TYPE UUID        USING job_id::uuid,
    ALTER COLUMN at     TYPE TIMESTAMPTZ USING at::timestamptz;

ALTER TABLE job_timings
    ALTER COLUMN finished_at TYPE TIMESTAMPTZ USING finished_at::timestamptz;

ALTER TABLE audit_log
    ALTER COLUMN detail_json DROP DEFAULT;

ALTER TABLE audit_log
    ALTER COLUMN at          TYPE TIMESTAMPTZ USING at::timestamptz,
    ALTER COLUMN user_id     TYPE UUID        USING NULLIF(user_id, '')::uuid,
    ALTER COLUMN detail_json TYPE JSONB       USING detail_json::jsonb;

ALTER TABLE audit_log
    ALTER COLUMN detail_json SET DEFAULT '{}'::jsonb;

ALTER TABLE settings
    ALTER COLUMN value_json TYPE JSONB       USING value_json::jsonb,
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at::timestamptz;

ALTER TABLE labd_instance
    ALTER COLUMN instance_id TYPE UUID        USING instance_id::uuid,
    ALTER COLUMN created_at  TYPE TIMESTAMPTZ USING created_at::timestamptz;

-- Images, Active Build VMs & Resumable Upload Sessions

ALTER TABLE images
    ALTER COLUMN id                TYPE UUID        USING id::uuid,
    ALTER COLUMN built_from        TYPE UUID        USING NULLIF(built_from, '')::uuid,
    ALTER COLUMN job_id            TYPE UUID        USING NULLIF(job_id, '')::uuid,
    ALTER COLUMN created_at        TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN created_by        TYPE UUID        USING NULLIF(created_by, '')::uuid,
    ALTER COLUMN source_machine_id TYPE UUID        USING NULLIF(source_machine_id, '')::uuid;

ALTER TABLE image_build_inputs
    ALTER COLUMN image_id        TYPE UUID USING image_id::uuid,
    ALTER COLUMN source_image_id TYPE UUID USING source_image_id::uuid;

ALTER TABLE active_build_vms
    ALTER COLUMN job_id     TYPE UUID        USING NULLIF(job_id, '')::uuid,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz;

ALTER TABLE upload_sessions
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN user_id    TYPE UUID        USING NULLIF(user_id, '')::uuid,
    ALTER COLUMN job_id     TYPE UUID        USING NULLIF(job_id, '')::uuid,
    ALTER COLUMN expires_at TYPE TIMESTAMPTZ USING expires_at::timestamptz,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz;

-- Generic Software Packs, Profiles & Runbooks (ADR-0008)

ALTER TABLE software_packs
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at::timestamptz;

ALTER TABLE pack_profiles
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN pack_id    TYPE UUID        USING pack_id::uuid,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at::timestamptz;

ALTER TABLE pack_artifacts
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN pack_id    TYPE UUID        USING pack_id::uuid,
    ALTER COLUMN profile_id TYPE UUID        USING NULLIF(profile_id, '')::uuid,
    ALTER COLUMN fetched_at TYPE TIMESTAMPTZ USING fetched_at::timestamptz,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz;

ALTER TABLE pack_profile_secrets
    ALTER COLUMN profile_id TYPE UUID        USING profile_id::uuid,
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at::timestamptz;

ALTER TABLE machine_packs
    ALTER COLUMN machine_id        TYPE UUID        USING machine_id::uuid,
    ALTER COLUMN pack_id           TYPE UUID        USING pack_id::uuid,
    ALTER COLUMN profile_id        TYPE UUID        USING NULLIF(profile_id, '')::uuid,
    ALTER COLUMN installed_at      TYPE TIMESTAMPTZ USING NULLIF(installed_at, '')::timestamptz,
    ALTER COLUMN checked_at        TYPE TIMESTAMPTZ USING NULLIF(checked_at, '')::timestamptz,
    ALTER COLUMN logs_job_id       TYPE UUID        USING NULLIF(logs_job_id, '')::uuid,
    ALTER COLUMN logs_collected_at TYPE TIMESTAMPTZ USING NULLIF(logs_collected_at, '')::timestamptz,
    ALTER COLUMN updated_at        TYPE TIMESTAMPTZ USING updated_at::timestamptz;

ALTER TABLE machine_pack_steps
    ALTER COLUMN machine_id TYPE UUID        USING machine_id::uuid,
    ALTER COLUMN pack_id    TYPE UUID        USING pack_id::uuid,
    ALTER COLUMN done_by    TYPE UUID        USING done_by::uuid,
    ALTER COLUMN done_at    TYPE TIMESTAMPTZ USING done_at::timestamptz;

ALTER TABLE runbook_scripts
    ALTER COLUMN id         TYPE UUID        USING id::uuid,
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at::timestamptz,
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at::timestamptz;

ALTER TABLE runbook_secrets
    ALTER COLUMN script_id  TYPE UUID        USING script_id::uuid,
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at::timestamptz;

-- ---------- 3. Recreate foreign keys on native UUID columns ----------

ALTER TABLE user_sessions
    ADD CONSTRAINT user_sessions_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE;

ALTER TABLE user_invites
    ADD CONSTRAINT user_invites_created_by_fkey
    FOREIGN KEY (created_by) REFERENCES users(id);

ALTER TABLE user_totp_recovery_codes
    ADD CONSTRAINT user_totp_recovery_codes_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE;

ALTER TABLE api_tokens
    ADD CONSTRAINT api_tokens_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE;

ALTER TABLE user_tours
    ADD CONSTRAINT user_tours_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE;

ALTER TABLE node_join_tokens
    ADD CONSTRAINT node_join_tokens_created_by_fkey
    FOREIGN KEY (created_by) REFERENCES users(id);

ALTER TABLE machines
    ADD CONSTRAINT machines_owner_id_fkey
    FOREIGN KEY (owner_id) REFERENCES users(id);

ALTER TABLE machine_guest
    ADD CONSTRAINT machine_guest_machine_id_fkey
    FOREIGN KEY (machine_id) REFERENCES machines(id) ON DELETE CASCADE;

ALTER TABLE machine_archives
    ADD CONSTRAINT machine_archives_machine_id_fkey
    FOREIGN KEY (machine_id) REFERENCES machines(id) ON DELETE CASCADE;

ALTER TABLE console_recordings
    ADD CONSTRAINT console_recordings_machine_id_fkey
    FOREIGN KEY (machine_id) REFERENCES machines(id) ON DELETE CASCADE;

ALTER TABLE jobs
    ADD CONSTRAINT jobs_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES users(id);

ALTER TABLE upload_sessions
    ADD CONSTRAINT upload_sessions_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE SET NULL;

ALTER TABLE upload_sessions
    ADD CONSTRAINT upload_sessions_job_id_fkey
    FOREIGN KEY (job_id) REFERENCES jobs(id) ON DELETE SET NULL;

ALTER TABLE image_build_inputs
    ADD CONSTRAINT image_build_inputs_image_id_fkey
    FOREIGN KEY (image_id) REFERENCES images(id) ON DELETE CASCADE;

ALTER TABLE pack_profiles
    ADD CONSTRAINT pack_profiles_pack_id_fkey
    FOREIGN KEY (pack_id) REFERENCES software_packs(id) ON DELETE RESTRICT;

ALTER TABLE pack_artifacts
    ADD CONSTRAINT pack_artifacts_pack_id_fkey
    FOREIGN KEY (pack_id) REFERENCES software_packs(id) ON DELETE CASCADE;

ALTER TABLE pack_artifacts
    ADD CONSTRAINT pack_artifacts_profile_id_fkey
    FOREIGN KEY (profile_id) REFERENCES pack_profiles(id) ON DELETE CASCADE;

ALTER TABLE pack_profile_secrets
    ADD CONSTRAINT pack_profile_secrets_profile_id_fkey
    FOREIGN KEY (profile_id) REFERENCES pack_profiles(id) ON DELETE CASCADE;

ALTER TABLE machine_packs
    ADD CONSTRAINT machine_packs_machine_id_fkey
    FOREIGN KEY (machine_id) REFERENCES machines(id) ON DELETE CASCADE;

ALTER TABLE machine_packs
    ADD CONSTRAINT machine_packs_pack_id_fkey
    FOREIGN KEY (pack_id) REFERENCES software_packs(id) ON DELETE RESTRICT;

ALTER TABLE machine_packs
    ADD CONSTRAINT machine_packs_profile_id_fkey
    FOREIGN KEY (profile_id) REFERENCES pack_profiles(id) ON DELETE SET NULL;

ALTER TABLE machine_pack_steps
    ADD CONSTRAINT machine_pack_steps_done_by_fkey
    FOREIGN KEY (done_by) REFERENCES users(id) ON DELETE RESTRICT;

ALTER TABLE machine_pack_steps
    ADD CONSTRAINT machine_pack_steps_machine_id_pack_id_fkey
    FOREIGN KEY (machine_id, pack_id) REFERENCES machine_packs(machine_id, pack_id) ON DELETE CASCADE;

ALTER TABLE runbook_secrets
    ADD CONSTRAINT runbook_secrets_script_id_fkey
    FOREIGN KEY (script_id) REFERENCES runbook_scripts(id) ON DELETE CASCADE;
