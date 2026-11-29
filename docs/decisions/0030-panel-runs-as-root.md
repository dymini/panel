---
created_at: "2026-11-29T03:51:05.392402530+00:00"
doc: docs/decisions/0030-panel-runs-as-root.md
id: "0030"
links:
  - US-142
notes: "The panel manages the whole machine (Docker socket, host files, backups, edge services, host scans); with the Docker socket it is root-equivalent anyway, and the uid 10001 drop caused permission failures (cache files, host paths). The entrypoint still migrates ownership and shares cache files with gid 65532; DYMINI_PANEL_RUN_AS=dymini-panel restores the 0.16.1 behaviour."
status: accepted
title: Panel runs as root by default; unprivileged mode is opt-in
type: decision
updated_at: "2026-11-29T03:51:05.392404346+00:00"
verify: null
---

# Panel runs as root by default; unprivileged mode is opt-in
