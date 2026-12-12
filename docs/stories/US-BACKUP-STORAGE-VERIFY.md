---
contract: null
created_at: "2026-12-12T14:34:21.534503726+00:00"
e2e: 0
evidence: null
id: US-BACKUP-STORAGE-VERIFY
integration: 1
lane: normal
links:
  - IN-075
notes: "Verified with cargo fmt --check, cargo clippy --workspace --all-targets -- -D warnings, dymini-panel-core (193 tests), openapi_snapshot (2), mcp parity (2), panel unit (15), backup unit (10), tests/backups (3), tests/panel (5 incl. verify_storage_repository_and_run_backups_without_docker), pnpm --dir web check:i18n, and pnpm --dir web build."
platform: 0
status: implemented
title: Fix backup and verification bugs and add storage repository backup verification
type: story
unit: 1
updated_at: "2026-12-12T15:09:46.684525521+00:00"
verify: null
---

# Fix backup and verification bugs and add storage repository backup verification
