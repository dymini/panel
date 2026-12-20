-- Dual-primary / multi-primary active-active cluster support.
-- Multiple primary nodes ('local' and 'primary') share PostgreSQL and the master
-- key, run cloudflared connectors with the same Cloudflare Tunnel token to share
-- traffic, and reconcile routes, tunnel connectors, and opt-in replicated apps.

ALTER TABLE servers DROP CONSTRAINT IF EXISTS servers_kind_check;
ALTER TABLE servers
    ADD CONSTRAINT servers_kind_check CHECK (kind IN ('local', 'primary', 'remote'));

ALTER TABLE servers
    ADD COLUMN IF NOT EXISTS peer_url TEXT,
    ADD COLUMN IF NOT EXISTS tunnel_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS tunnel_replicas INTEGER NOT NULL DEFAULT 2
        CHECK (tunnel_replicas BETWEEN 0 AND 5),
    ADD COLUMN IF NOT EXISTS tunnel_replicas_running INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS tunnel_status JSONB,
    ADD COLUMN IF NOT EXISTS cluster_version TEXT,
    ADD COLUMN IF NOT EXISTS cluster_token_hash TEXT,
    ADD COLUMN IF NOT EXISTS cluster_join_token_hash TEXT,
    ADD COLUMN IF NOT EXISTS cluster_join_expires_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS cluster_join_config JSONB,
    ADD COLUMN IF NOT EXISTS is_cluster_leader BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS last_cluster_sync_at TIMESTAMPTZ;

CREATE UNIQUE INDEX IF NOT EXISTS servers_cluster_token_hash_idx
    ON servers (cluster_token_hash)
    WHERE cluster_token_hash IS NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS servers_cluster_join_token_hash_idx
    ON servers (cluster_join_token_hash)
    WHERE cluster_join_token_hash IS NOT NULL;

-- Backfill existing local primary server with current tunnel settings.
UPDATE servers
SET tunnel_enabled = COALESCE((SELECT tunnel_id IS NOT NULL FROM cloudflare_settings WHERE id = TRUE), FALSE),
    tunnel_replicas = COALESCE((SELECT replicas FROM cloudflare_settings WHERE id = TRUE), 2)
WHERE kind = 'local';

-- Monotonic version bumped whenever routes, certs, cache, access, static pages,
-- or tunnel settings change so every primary node reconciles promptly.
ALTER TABLE panel_settings
    ADD COLUMN IF NOT EXISTS cluster_route_version BIGINT NOT NULL DEFAULT 1;

-- Active-active service replication across all primary nodes.
ALTER TABLE services
    ADD COLUMN IF NOT EXISTS cluster_replicated BOOLEAN NOT NULL DEFAULT FALSE;

-- Per-primary-node container tracking for replicated services.
CREATE TABLE IF NOT EXISTS service_node_containers (
    service_id UUID NOT NULL REFERENCES services (id) ON DELETE CASCADE,
    server_id UUID NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    container_id TEXT NOT NULL,
    container_name TEXT NOT NULL,
    image_ref TEXT NOT NULL,
    generation INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'running',
    last_error TEXT,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (service_id, server_id)
);

CREATE INDEX IF NOT EXISTS service_node_containers_server_idx
    ON service_node_containers (server_id);
