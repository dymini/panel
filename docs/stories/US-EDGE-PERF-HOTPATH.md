---
contract: null
created_at: "2026-12-07T04:37:39.552445336+00:00"
e2e: 0
evidence: null
id: US-EDGE-PERF-HOTPATH
integration: 1
lane: high_risk
links:
  - IN-073
notes: "Implemented Phase 1: mimalloc, zero-alloc EdgeBody/header/path hot path, ALPN direct H1/H2 dispatch with tuned flow-control windows, persistent TLS Ticketer/session cache across reloads, non-blocking batched access logger, bounded keyed-HMAC Basic Auth cache (Edge + TunnelProxy), separate dymini-edge-switch helper binary, container OOM/nofile limits, stat-based reload. Measured +31% prod HTTP/1.1 RPS (31.8k->41.6k), +24% prod H2 RPS (29.0k->36.1k), Basic Auth 17->40,855 RPS (2,403x), binary 12->7.5 MiB."
platform: 0
status: implemented
title: "Optimize Dymini Edge hot path, allocator, TLS resumption, H2 flow control, async logging, Basic Auth cache, and slim binary"
type: story
unit: 1
updated_at: "2026-12-07T04:49:19.255322621+00:00"
verify: null
---

# Optimize Dymini Edge hot path, allocator, TLS resumption, H2 flow control, async logging, Basic Auth cache, and slim binary
