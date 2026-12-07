---
contract: null
created_at: "2026-12-07T04:37:39.647854131+00:00"
e2e: 0
evidence: null
id: US-EDGE-PERF-GATE
integration: 1
lane: high_risk
links:
  - IN-073
notes: "Implemented Phase 3a: lock-free bounded 65,536-slot atomic GCRA rate limiter in Dymini Edge, in-process Access bypass_paths short-circuit, minimal-header gate forwarding, native 128-bucket log-linear HDR latency histogram + --metrics-listen (/metrics + /stats), and panel EdgeMemory/edge_gate optimizations (cached gate_secret, Arc<Vec<RateRule>>, bounded buckets, async batched UNNEST rate_limit_blocks)."
platform: 0
status: implemented
title: "Add in-process GCRA rate limiting, Access bypass and gate caching, and native HDR latency metrics"
type: story
unit: 1
updated_at: "2026-12-07T05:01:26.402672640+00:00"
verify: null
---

# Add in-process GCRA rate limiting, Access bypass and gate caching, and native HDR latency metrics
