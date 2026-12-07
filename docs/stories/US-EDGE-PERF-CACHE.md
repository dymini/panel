---
contract: null
created_at: "2026-12-07T04:37:39.691946517+00:00"
e2e: 0
evidence: null
id: US-EDGE-PERF-CACHE
integration: 1
lane: high_risk
links:
  - IN-073
notes: "64-shard dymini-panel-cache (dynamic threads, ArcSwap, atomic stats, DNS cache, mimalloc) + zero-hop in-process L1 HTTP cache in dymini-edge (--cache-rules, --cache-memory-bytes, POST /cache/purge); 20 edge tests + 8 cache tests + 192 core tests passing"
platform: 0
status: implemented
title: "Shard cache store, optimize cache rules, and add optional zero-hop in-process L1 HTTP cache in Dymini Edge"
type: story
unit: 1
updated_at: "2026-12-07T05:14:24.193256230+00:00"
verify: null
---

# Shard cache store, optimize cache rules, and add optional zero-hop in-process L1 HTTP cache in Dymini Edge
