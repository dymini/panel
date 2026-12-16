# Dual-primary active-active cluster

Run two (or more) full Dymini Panel primary nodes in parallel and share incoming
traffic across them by running `cloudflared` connectors with the **same
Cloudflare Tunnel token** on every primary node.

```
                         Cloudflare Edge (Tunnel T)
                         ┌───────────┴───────────┐
              cloudflared (Token T)   cloudflared (Token T)
                         │                       │
                 Primary Node 1           Primary Node 2
                 dymini-panel :8081       dymini-panel :8081
                 (UI/API, Static, Apps)   (UI/API, Static, Apps)
                         └───────────┬───────────┘
                           Shared PostgreSQL + Master Key
```

Keep the primaries on the same version before enabling database HA. Use **Manage primary updates** to open [System → Updates](updates.md#update-a-second-primary) and update each older node. Versions before 0.31.0 require a one-time command on the selected host.

## How traffic sharing works

1. **Shared Cloudflare Tunnel token.** Every primary node with **Share tunnel**
   enabled runs its own `dymini-panel-cloudflared-1..N` containers using the
   exact same `TUNNEL_TOKEN` from `cloudflare_settings`. Cloudflare's edge sees
   connectors from both nodes under one tunnel and automatically load-balances
   and fails over requests across them.
2. **Panel, Access Portal, and Static Pages.** Both primary nodes serve the
   panel UI/API, Dymini Panel Access portal, and static HTML pages directly from
   the shared PostgreSQL database using the shared `master.key`. Sessions, CSRF
   tokens, passkeys, MFA, API tokens, and Access cookies work seamlessly no
   matter which primary node receives a request.
3. **Active-active application replication.** On any application service hosted
   on a primary node, enable **Active-active primary replication** (on the
   service's **General** tab or `PATCH /api/v1/services/{id}/replication`).
   Every primary node's cluster reconciler automatically pulls the image,
   decrypts runtime environment variables, rolls out a local container on
   `dymini-panel-proxy`, and serves that app locally with zero extra hop.
4. **Peer forwarding fallback.** For single-node services that are not
   replicated, setting a private/VPN **Peer origin URL** (for example
   `http://10.0.0.1:8081`) lets peer primary nodes forward requests for that
   hostname directly to the owning primary node's tunnel origin with loop
   protection (`X-Dymini-Peer-Hop`).
5. **Cluster coordination without duplicate jobs.** Primary nodes elect one
   leader via a PostgreSQL session advisory lock. Only the leader runs
   singleton background schedules (scheduled backups, alert notifications,
   metrics rollups, log retention, image watch, and release checks). If the
   leader goes offline, PostgreSQL immediately releases the lock and the peer
   primary takes over within seconds.

## Deploy the 2nd primary node with one command

If the original install URL still points to an HTTP address, the deploy command uses the configured HTTPS panel domain. If no domain is configured, use your reachable HTTPS address for both the installer download and `--server`. The installer uses that address in place of the old HTTP public URL and default database bridge. An explicit **Direct bridge URL** takes precedence for the database connection. This applies to new installations. Existing bridge containers keep their current configuration.

1. On Primary Node 1, open **Servers** or **Security → Cloudflare → Tunnel &
   connectors** and scroll to **Dual-primary cluster (Shared Cloudflare Tunnel)**.
2. Enter a name for the second primary node (for example `primary-2`), choose:
   - **Built-in tunnel bridge (zero-config)** — Primary 2 runs
     `dymini-panel-server db-bridge` to tunnel PostgreSQL over an authenticated
     WebSocket (`/mcp/api/v1/cluster/db-tunnel`), which works even when Primary
     1 runs local Docker PostgreSQL with all inbound ports closed behind
     Cloudflare Tunnel.
   - **Shared PostgreSQL URL (HA failover)** — Both primary nodes connect
     directly to a shared external PostgreSQL instance so Primary 2 remains
     100% available even if Primary 1 powers off completely.
3. Choose how many `cloudflared` replicas to run on Primary 2 and click
   **Generate 1-command deploy**.
4. Run the single generated command as root on Server 2:

   ```sh
   curl -fsSL https://panel.example.com/mcp/install-primary.sh | sudo sh -s -- \
     --server https://panel.example.com --token pjoin_...
   ```

The one-time join token expires in one hour and is atomically consumed on first
use. The script installs Docker if needed, retrieves the cluster bootstrap
bundle over HTTPS, writes `/etc/dymini-panel/master.key` and node identity with
mode `0600`, starts `dymini-panel-db-bridge` (in bridge mode), Traefik, Cache,
`dymini-panel`, and the shared `dymini-panel-cloudflared-1..N` connectors.

## Environment variables

| Variable | Meaning |
| --- | --- |
| `DYMINI_PANEL_NODE_ID` | UUID of this primary node's row in `servers` (set automatically by `install-primary.sh`). |
| `DYMINI_PANEL_DB_BRIDGE` | Set to `true` on bridged primary nodes so `/api/v1/cluster/db-tunnel` returns `503` instead of looping back through Cloudflare Tunnel. |
| `DYMINI_PANEL_PEER_URL` | Optional private/VPN origin URL (`http://<private-ip>:8081`) advertised to peer primaries for forwarding single-node tunnel routes. |

## API and MCP

All cluster management endpoints are available on the HTTP API and MCP under the
`system` scope (admin + Full control for writes; Operate can read). Service
replication endpoints use the `catalog` scope.

| Method | Path | Scope | Purpose |
| --- | --- | --- | --- |
| GET | `/api/v1/cluster/primaries` | `system:read` | List primary nodes, shared tunnel status, replicated services, and HA databases |
| POST | `/api/v1/cluster/primaries` | `system:write` | Add a primary node and generate its 1-command deploy script |
| PATCH | `/api/v1/cluster/primaries/{id}` | `system:write` | Toggle tunnel sharing, change per-node replica count, or update `peer_url` |
| PATCH | `/api/v1/cluster/settings` | `system:write` | Toggle automatic parallel database HA and automatic failover promotion |
| POST | `/api/v1/cluster/primaries/{id}/join-token` | `system:write` | Issue a fresh one-time join token and 1-command deploy script |
| DELETE | `/api/v1/cluster/primaries/{id}` | `system:write` | Remove a peer primary node and immediately revoke its cluster token |
| GET | `/api/v1/services/{id}/replication` | `catalog:read` | Inspect active-active replication status across primary nodes |
| PATCH | `/api/v1/services/{id}/replication` | `catalog:write` | Enable or disable active-active replication across all primary nodes |
| GET | `/api/v1/services/{id}/database-ha` | `databases:read` | Inspect parallel database HA topology, role, and replication lag |
| PATCH | `/api/v1/services/{id}/database-ha` | `databases:write` | Enable or disable parallel HA replication for a database service |
| POST | `/api/v1/services/{id}/database-ha/promote` | `databases:write` | Promote an online standby primary node to become the active primary |

## Automatic parallel database HA

By default (`auto_database_ha = true`), as soon as a second primary node joins and
reports online, the cluster leader automatically converts eligible standalone
managed databases (**PostgreSQL**, **MySQL**, **MariaDB**, and **Redis**) into
parallel HA mode:

1. **Zero-config authenticated tunnel.** Each peer primary node starts a local
   `dymini-panel-dbha-bridge-<id>` container tunnelling to the database's active
   primary over `/mcp/api/v1/cluster/service-db-tunnel/{id}` using its cluster
   bearer token, so replication works even when all inbound database ports are
   closed behind Cloudflare Tunnel.
2. **Parallel streaming standbys.** Peer primary nodes run `<container>-replica`
   with a dedicated local Docker volume (`db-<container>-replica`) continuously
   streaming from the primary (`pg_basebackup` + WAL streaming for PostgreSQL,
   `--replicaof` for Redis, and binlog/GTID replication for MySQL/MariaDB).
3. **Automatic zero-downtime rollback on failure.** While a database is
   converting (`ha_transition_state = converting`), the original primary
   container continues serving live traffic untouched. Once a peer standby
   reaches `streaming`, the transition is marked `active`. If primary
   preparation fails, a standby errors, or conversion times out (after 180s),
   Rudder records the exact failure reason (`ha_last_error`), automatically
   rolls the database back to single-database standalone mode
   (`ha_transition_state = rolled_back`, `ha_enabled = false`), cleans up
   standby and bridge containers on peer nodes, and prevents retry loops until
   you fix the issue and click **Retry HA conversion**.
4. **Operator control & failover.** Disabling HA on a specific database sets
   `ha_opt_out = true` so the auto-enabler respects your choice. Administrators
   can promote any online streaming standby with **Promote to primary** (or opt
   into automatic failover promotion when a primary node goes offline under
   **Dual-primary cluster → Automatic parallel database HA**). Promotion refuses
   standbys that are not yet `streaming` and stops the demoted primary container
   (preserving its volume) to prevent split-brain.
