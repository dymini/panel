---
created_at: "2026-12-04T09:05:25.160885556+00:00"
doc: docs/decisions/0034-rust-tunnel-origin.md
id: 0034-rust-tunnel-origin
links:
  - US-TUNNEL-RUST-PROXY
notes: "Cloudflared uses an unpublished HTTP listener on the local Docker proxy network. The panel stages the routing table before updating the tunnel, dispatches with pooled streaming HTTP and evaluates the shared edge gate in-process. Traefik serves direct domains and preserves its prior origin during connector convergence and rollback."
status: accepted
title: Serve Cloudflare Tunnel HTTP origins in the Rust panel
type: decision
updated_at: "2026-12-04T09:05:25.160887680+00:00"
verify: null
---

# Serve Cloudflare Tunnel HTTP origins in the Rust panel
