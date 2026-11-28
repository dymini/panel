---
contract: web/openapi.json
created_at: "2026-11-28T16:39:26.721940502+00:00"
e2e: 1
evidence: null
id: US-DB-CONSOLE
integration: 1
lane: high_risk
notes: "Released in v0.18.0. Core rules + server API + MCP + web + iOS; docker round trip on postgres 16, mysql 8.4, mariadb 11.4, redis 7.4."
platform: 1
status: implemented
title: "Database console and insights on web, iOS and MCP with agent access policy"
type: story
unit: 1
updated_at: "2026-11-28T19:21:44.868902725+00:00"
verify: cargo test --workspace; pnpm build; bun run typecheck
---

# Database console and insights on web, iOS and MCP with agent access policy
