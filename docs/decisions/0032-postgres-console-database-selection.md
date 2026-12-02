---
created_at: "2026-12-02T16:18:38.348473842+00:00"
doc: docs/decisions/0032-postgres-console-database-selection.md
id: "0032"
links:
  - US-POSTGRES-CONSOLE-DATABASES
  - "0029"
  - "0031"
notes: "PostgreSQL console requests may choose a logical database in the same instance. The stored login, its PostgreSQL privileges, and the connection-level agent policy apply to every selection. Compose connections remain read-only, and changing the default database preserves the connection ID, password, and settings. History samples the configured default."
status: accepted
title: PostgreSQL database selection uses the saved connection and agent policy
type: decision
updated_at: "2026-12-02T16:18:38.348474944+00:00"
verify: null
---

# PostgreSQL database selection uses the saved connection and agent policy
