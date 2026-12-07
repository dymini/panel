---
contract: null
created_at: "2026-12-07T04:37:39.605858130+00:00"
e2e: 0
evidence: null
id: US-EDGE-PERF-POOL
integration: 1
lane: high_risk
links:
  - IN-073
notes: "Implemented Phase 2: 32-shard LIFO HTTP/1.1 & HTTP/2 upstream pool (UpstreamPool + PooledIncoming EOF return, up to 1,024 idle conns/upstream, zero-alloc origin-form URIs), single-flight 3s DNS cache with instant connect-error invalidation, and socket2 SO_REUSEPORT multi-listeners (backlog 8192 + TCP keepalive). Measured 2w prod HTTP/1.1 43,836 req/s (+38% vs baseline, p99 1.03ms), 2w bench 44,925 req/s (p99 0.99ms), 6w h1 90,102 req/s, 6w h2-mux 113,303 req/s."
platform: 0
status: implemented
title: "Replace hyper-util global pool with sharded upstream pool, async DNS cache, and socket2 SO_REUSEPORT tuning"
type: story
unit: 1
updated_at: "2026-12-07T04:55:19.310939449+00:00"
verify: null
---

# Replace hyper-util global pool with sharded upstream pool, async DNS cache, and socket2 SO_REUSEPORT tuning
