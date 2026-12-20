---
created_at: "2026-12-13T10:20:27.002545608+00:00"
doc: docs/decisions/0037-dual-primary-cluster.md
id: 0037-dual-primary-cluster
links:
  - US-DUAL-PRIMARY
notes: "Primary nodes share PostgreSQL (direct shared URL or built-in WSS DB bridge over /mcp/api/v1/cluster/db-tunnel) and the master key, identify via DYMINI_PANEL_NODE_ID, and run local cloudflared connectors with the same Cloudflare Tunnel token so Cloudflare load-balances traffic across all primary nodes. A PostgreSQL advisory lock elects one leader for singleton background schedules; every primary node reconciles routes, tunnel connectors, and opt-in active-active application services locally and deploys via a single-command install-primary.sh script."
status: accepted
title: Dual-primary active-active cluster sharing a Cloudflare Tunnel
type: decision
updated_at: "2026-12-13T10:20:27.002547983+00:00"
verify: null
---

# Dual-primary active-active cluster sharing a Cloudflare Tunnel
