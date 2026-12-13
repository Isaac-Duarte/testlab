-- Outbound alerting webhooks and delivery history for Testlab observability and fleet ops.

CREATE TABLE IF NOT EXISTS webhooks (
    id          UUID PRIMARY KEY,
    name        TEXT NOT NULL,
    url         TEXT NOT NULL,
    format      TEXT NOT NULL DEFAULT 'generic'
        CHECK (format IN ('generic', 'slack', 'discord')),
    secret_enc  TEXT NULL,
    events      TEXT[] NOT NULL
        CHECK (array_position(events, NULL) IS NULL),
    enabled     BOOLEAN NOT NULL DEFAULT TRUE,
    created_by  UUID NULL REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS webhook_deliveries (
    id          UUID PRIMARY KEY,
    webhook_id  UUID NOT NULL REFERENCES webhooks(id) ON DELETE CASCADE,
    event       TEXT NOT NULL,
    status_code INTEGER NULL,
    ok          BOOLEAN NOT NULL,
    error       TEXT NULL,
    duration_ms INTEGER NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS webhook_deliveries_webhook_created_idx
    ON webhook_deliveries (webhook_id, created_at DESC);
