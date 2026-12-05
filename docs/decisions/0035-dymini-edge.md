---
created_at: "2026-12-05T04:19:21.422097384+00:00"
doc: docs/decisions/0035-dymini-edge.md
id: 0035-dymini-edge
links:
  - US-EDGE-RUNTIME
notes: "Run the ingress independently of the panel and publish validated route and TLS snapshots. Reuse the Tunnel origin path normalization and header sanitation helpers. The host performs beta cutover and rollback, and Traefik remains selectable per node."
status: accepted
title: Use a standalone Rust ingress for Dymini Edge
type: decision
updated_at: "2026-12-05T04:19:21.422098306+00:00"
verify: null
---

# Use a standalone Rust ingress for Dymini Edge
