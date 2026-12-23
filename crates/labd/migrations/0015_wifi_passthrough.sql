-- Persist physical USB Wi-Fi adapter passthrough leases per machine with per-node exclusivity.

ALTER TABLE machines
    ADD COLUMN IF NOT EXISTS wifi_json JSONB,
    ADD COLUMN IF NOT EXISTS wifi_adapter_id TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_machines_node_wifi_adapter
    ON machines (node_id, wifi_adapter_id)
    WHERE wifi_adapter_id IS NOT NULL
      AND state NOT IN ('archived', 'deleting');
