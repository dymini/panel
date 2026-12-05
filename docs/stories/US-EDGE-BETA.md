---
contract: null
created_at: "2026-12-05T04:13:51.357460170+00:00"
e2e: 1
evidence: null
id: US-EDGE-BETA
integration: 1
lane: high_risk
links:
  - IN-072
notes: "Chromium verified both dashboard switch actions, confirmations and status polling using an API fixture. OpenAPI and MCP route coverage passed. Runtime tests covered TLS streaming, Traefik certificate import, WebSockets and gRPC trailers. Docker verified reload, retained routing after invalid config, a gate denial, custom rate-limit headers, and sanitized identity. With two vCPUs each, Edge measured 1.71x HTTP/1.1 and 1.96x HTTP/2 HTTPS throughput versus Traefik v3.3 in the same small-response workload."
platform: 1
status: implemented
title: "Expose the Dymini Edge Beta dashboard and MCP controls, and verify functional and performance parity"
type: story
unit: 0
updated_at: "2026-12-05T05:01:59.111243564+00:00"
verify: null
---

# Expose the Dymini Edge Beta dashboard and MCP controls, and verify functional and performance parity
