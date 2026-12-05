---
contract: null
created_at: "2026-12-05T04:13:51.314859215+00:00"
e2e: 0
evidence: null
id: US-EDGE-CUTOVER
integration: 1
lane: high_risk
links:
  - IN-072
notes: "Built the static Linux x86-64 binary with the release toolchain and used the repository Edge Dockerfile in an isolated Docker daemon. Verified successful HTTPS handover in both directions, preflight rejection without touching Traefik when a certificate or backend is missing, retry through Traefik’s initial 404 while it loads routes, rollback on a production listener failure, and recovery of an interrupted handover."
platform: 1
status: implemented
title: Switch a node between Traefik and Dymini Edge with preflight and independent rollback
type: story
unit: 0
updated_at: "2026-12-05T05:01:58.874022717+00:00"
verify: null
---

# Switch a node between Traefik and Dymini Edge with preflight and independent rollback
