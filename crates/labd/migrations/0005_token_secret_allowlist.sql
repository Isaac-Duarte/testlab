-- Optional per-token allowlist of secret_refs ('pack:<slug>/<key>' or 'runbook:<slug>/<key>')
-- permitted for POST /api/machines/{id}/type-secret.
-- NULL = unrestricted (subject to manifest allow_type_secret = true and machine/OS scope).
-- Empty array '{}' = deny all type-secret calls for this token.

ALTER TABLE api_tokens
    ADD COLUMN allowed_secret_refs TEXT[];
