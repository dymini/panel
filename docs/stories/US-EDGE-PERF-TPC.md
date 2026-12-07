---
contract: null
created_at: "2026-12-07T04:37:39.734667402+00:00"
e2e: 0
evidence: null
id: US-EDGE-PERF-TPC
integration: 1
lane: high_risk
links:
  - IN-073
notes: "Thread-per-Core shared-nothing runtime (pinned current_thread per core, cgroup v1/v2 + sched_getaffinity detection, worker-private Snapshot & WorkerPool, TCP_DEFER_ACCEPT, tuned H1/H2 windows) + automated PGO build script (deploy/release/pgo-edge.sh) wired into release.yml; 2w H1 62.9k RPS (+64.6%), 2w H2 55.5k RPS (+69.0%), 2w H2-mux L1 Cache HIT 274.4k RPS, 4w H1 99.5k RPS"
platform: 0
status: implemented
title: Run Dymini Edge on a thread-per-core shared-nothing runtime with optional HTTP/3 and PGO release builds
type: story
unit: 1
updated_at: "2026-12-07T07:57:08.379053742+00:00"
verify: null
---

# Run Dymini Edge on a thread-per-core shared-nothing runtime with optional HTTP/3 and PGO release builds
