---
created_at: "2026-12-07T04:37:39.777361938+00:00"
doc: docs/decisions/0036-edge-performance-architecture.md
id: 0036-edge-performance-architecture
links:
  - US-EDGE-PERF-HOTPATH
notes: "Keep Hyper 1.x + Tokio + aws-lc-rs instead of io_uring (blocked by default Docker seccomp) or Pingora rewrite (larger RSS and BoringSSL musl friction). Use mimalloc global allocator, separate dymini-edge-switch binary (exec-forwarded for backwards compatibility), thread-per-core current_thread workers with SO_REUSEPORT, local upstream connection pools keyed by UpstreamId, async DNS cache, in-process bounded GCRA rate limiting, native HDR latency metrics, and optional in-process L1 cache."
status: accepted
title: "Optimize Dymini Edge on thread-per-core Hyper 1.x with mimalloc, in-process rate limiting, and zero-hop L1 caching"
type: decision
updated_at: "2026-12-07T04:37:39.777362339+00:00"
verify: null
---

# Optimize Dymini Edge on thread-per-core Hyper 1.x with mimalloc, in-process rate limiting, and zero-hop L1 caching
