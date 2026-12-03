---
created_at: "2026-12-03T18:52:49.750293873+00:00"
doc: docs/decisions/0033-compose-database-extraction.md
id: "0033"
links:
  - US-COMPOSE-DB-EXTRACTION
notes: "Reuse the existing Docker container, data mounts and network aliases during extraction. Keep the connection ID and move credentials and settings atomically with the catalog record. A persistent exclusion record rewrites each source plan and disables Docker Compose orphan cleanup, so source edits, Git deployments and source removal cannot start or delete the adopted instance on its original storage."
status: accepted
title: Adopt running Compose databases without restarting them
type: decision
updated_at: "2026-12-03T18:52:49.750295867+00:00"
verify: null
---

# Adopt running Compose databases without restarting them
