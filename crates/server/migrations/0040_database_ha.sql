-- Automatic parallel high-availability (HA) database replication across primary cluster nodes.
-- When a new primary node successfully joins and comes online, eligible managed database
-- services are automatically converted to HA mode with streaming standbys running in parallel.

ALTER TABLE panel_settings
    ADD COLUMN IF NOT EXISTS auto_database_ha BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS auto_database_ha_failover BOOLEAN NOT NULL DEFAULT FALSE;

ALTER TABLE services
    ADD COLUMN IF NOT EXISTS ha_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS ha_opt_out BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS ha_mode TEXT NOT NULL DEFAULT 'standalone'
        CHECK (ha_mode IN ('standalone', 'auto', 'manual')),
    ADD COLUMN IF NOT EXISTS ha_primary_server_id UUID REFERENCES servers (id) ON DELETE SET NULL,
    ADD COLUMN IF NOT EXISTS ha_replication_secret_enc BYTEA;

CREATE INDEX IF NOT EXISTS services_ha_enabled_idx
    ON services (ha_enabled)
    WHERE ha_enabled = TRUE;

-- Per-primary-node HA topology and live replication status for managed databases.
CREATE TABLE IF NOT EXISTS database_ha_nodes (
    service_id UUID NOT NULL REFERENCES services (id) ON DELETE CASCADE,
    server_id UUID NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('primary', 'standby')),
    container_id TEXT,
    container_name TEXT,
    bridge_container_name TEXT,
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'initializing', 'streaming', 'primary', 'promoting', 'error', 'stopped')),
    replication_lag_bytes BIGINT,
    replication_lag_seconds DOUBLE PRECISION,
    wal_lsn TEXT,
    last_sync_at TIMESTAMPTZ,
    last_error TEXT,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (service_id, server_id)
);

CREATE INDEX IF NOT EXISTS database_ha_nodes_server_idx
    ON database_ha_nodes (server_id);
