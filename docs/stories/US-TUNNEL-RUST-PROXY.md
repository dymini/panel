---
contract: null
created_at: "2026-12-04T09:00:41.633411714+00:00"
e2e: 1
evidence: "Workspace: 517 passed, 0 failed, 1 ignored. Final server library: 126 passed. Final Cloudflare suite: 10 passed. cargo fmt --all --check and cargo clippy --workspace --all-targets -- -D warnings passed. A real cloudflared binary validated the ingress rule and the panel restored and served a persisted hostname on a local Docker network. Local Docker benchmark, 16 concurrent clients and a 1 KiB upstream, median of three 5-second runs for each mode: reused connections 9316 req/s and 3.40 ms p95 for Rust HTTP versus 6063 req/s and 5.24 ms p95 for Traefik v3.3 HTTPS; new connections 4933 req/s and 6.29 ms versus 928 req/s and 30.35 ms. No benchmark request failed. Cloudflare account changes were exercised through the API fixture."
id: US-TUNNEL-RUST-PROXY
integration: 1
lane: high_risk
notes: null
platform: 0
status: implemented
title: Route Cloudflare Tunnel traffic through the Rust proxy
type: story
unit: 1
updated_at: "2026-12-04T09:29:30.199407694+00:00"
verify: null
---

# Route Cloudflare Tunnel traffic through the Rust proxy
