---
created_at: "2026-11-28T18:02:43.525760942+00:00"
doc: docs/decisions/0029-database-console.md
id: "0029"
links:
  - US-DB-CONSOLE
notes: "Console calls exec psql/mysql/mariadb/redis-cli inside the database container through the node driver (local and remote alike; no published port, passwords only in exec env). SQL is split and classified in dymini-panel-core: client commands, COPY/LOAD DATA/file and program access are always refused; reads run in read-only sessions; destructive statements need confirm_destructive. Agent grants (MCP agents and the iOS app) are additionally bounded by database_console_settings.agent_access (off/read/read_write, default read), which agents may lower but never raise. Read-only POST endpoints (db/query, db/explain, db/redis/query) map to databases:read."
status: accepted
title: "Database console runs the engine's own client in the container, bounded by a per-database agent access policy"
type: decision
updated_at: "2026-11-28T18:02:43.525764364+00:00"
verify: null
---

# Database console runs the engine's own client in the container, bounded by a per-database agent access policy
