---
created_at: "2026-12-01T15:52:05.899834579+00:00"
doc: docs/decisions/0031-compose-databases.md
id: "0031"
links:
  - US-146
notes: "A Compose database connection is separate from the service catalog and identified by its stack ID and YAML service key. Stable connection IDs address the existing read-only database console and history. Resolve a single running container by Docker Compose labels, keep credentials encrypted, and default agent data access to off."
status: accepted
title: Compose owns deployment for attached databases
type: decision
updated_at: "2026-12-01T15:52:05.899835010+00:00"
verify: null
---

# Compose owns deployment for attached databases
