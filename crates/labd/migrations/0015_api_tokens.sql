-- Scoped Bearer API tokens for remote MCP and `labctl` CLI access.
-- Plaintext secrets are never stored: only `token_prefix` (`lab_<8hex>`) and
-- `token_hash` (hex SHA-256 of the full token).

CREATE TABLE api_tokens (
    id             TEXT PRIMARY KEY NOT NULL,
    user_id        TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name           TEXT NOT NULL,
    token_prefix   TEXT NOT NULL,
    token_hash     TEXT NOT NULL UNIQUE,
    scopes         TEXT NOT NULL,
    machine_prefix TEXT,
    created_at     TEXT NOT NULL,
    expires_at     TEXT,
    last_used_at   TEXT,
    revoked_at     TEXT
);
CREATE INDEX api_tokens_user ON api_tokens (user_id, created_at);
CREATE INDEX api_tokens_prefix ON api_tokens (token_prefix);
