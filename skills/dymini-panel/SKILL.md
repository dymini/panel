---
name: dymini-panel
description: Operate a self-hosted Dymini Panel — deploy and manage services, build and push images with the `dymini-panel` CLI, inspect services, safely check env keys, read filtered logs, purge cache, and search Dymini Panel's own documentation. Use when the user mentions Dymini Panel, dymini-panel.toml, legacy rudder.toml, `dymini-panel` commands, their Dymini Panel, or deploying to a server managed by Dymini Panel.
---

<!-- dymini-panel-skill: managed by `dymini-panel skills install` (dymini-panel {{VERSION}}). Re-run it to update; edits are overwritten. -->

# Dymini Panel

Dymini Panel is a self-hosted deployment panel (formerly named Rudder). A panel (web UI + API) manages **servers** (each runs a Dymini Panel agent), grouped into **projects → environments → services**. A service is an application, a compose stack, or a managed database. The panel also handles domains and certificates, HTTP cache, backups, logs and metrics, and image deploys.

You can drive it two ways. Use whichever is available; both do the same things.

- **`dymini-panel` CLI** — for work in a repository: build a Docker image, push it, deploy with health checks, inspect services, diff env keys, read filtered logs, rollback, purge cache. All read & write commands support `--json` (and `logs` supports `--format jsonl`).
- **Dymini Panel MCP server** — `<panel URL>/mcp` (or `<panel URL>/mcp?mode=semantic` for the compact 18-tool surface). Grants using the **Agent deploy** (`agent-deploy`) template expose only the compact safe semantic tools automatically.

Legacy compatibility: the CLI automatically detects `dymini-panel.toml` first and falls back to `rudder.toml` when `-f` is omitted. If an old `rudder` skill is still installed, remove it with `dymini-panel skills install --remove-legacy`.

## Look it up before you guess

Dymini Panel's documentation is built into each panel, so it always matches the installed version:

- MCP: `docs_search` with `{"q": "deploy an image"}` (or raw `get_v1_docs_search`), then `docs_read` with `{"name": "cli"}` (or `get_v1_docs__name_`). Needs `system:read`.
- CLI: `dymini-panel docs search "deploy an image"`, `dymini-panel docs read cli`, `dymini-panel docs list`.

Guides worth knowing: `cli`, `mcp`, `updates`, `cache`, `backups`, `stacks`, `cloudflare`, `security`, `logs`, `monitoring`.

## First steps in any session

1. Check who you are signed in as: `dymini-panel whoami --json` (CLI) or `dymini_panel_whoami` (MCP).
2. List services: `dymini-panel services --json` or `service_list` (MCP).
3. Inspect a service in one call (image tag, digest, domains, compose containers, redacted env keys, warnings): `dymini-panel inspect <service> --json` or `service_inspect` (MCP).
4. Refer to a service by UUID, name, `project/name`, or `project/environment/name` (in BOTH CLI and semantic MCP tools). If `dymini-panel.toml` (or `rudder.toml`) exists, its `service` is the default.

## Sign in (CLI)

```sh
dymini-panel login --url https://panel.example.com --device    # prints an 8-character code to approve in the panel
dymini-panel login --url https://panel.example.com --browser   # opens the browser
```

Do not put a token on the command line. An API token goes in `DYMINI_PANEL_TOKEN` or on stdin. `DYMINI_PANEL_URL` sets the panel address. Never print or commit tokens.

## Ship an image from a repository

`dymini-panel.toml` at the repository root:

```toml
service = "shop/prod/web"        # project/environment/name
dockerfile = "Dockerfile"
context = "."
platform = "linux/amd64"         # the server's architecture
checks = ["cargo test --workspace"]
# checks_cwd = "."               # optional; defaults to the directory containing dymini-panel.toml (NOT context)
```

```sh
dymini-panel build --progress summary                  # runs checks in config dir, builds with BuildKit, saves locally
dymini-panel push --deploy --dry-run                   # preview tag diff, DB containers, and missing .env.example keys
dymini-panel push --deploy --wait-health --rollback-on-fail
dymini-panel deploy shop/prod/web --wait-health        # deploy existing R2/registry/stack image and poll /health
dymini-panel rollback shop/prod/web [TAG]              # auto-picks previous tag when TAG is omitted
dymini-panel restart shop/prod/web --wait-health
dymini-panel images list                               # versions; also: prune --keep N, rollback TAG, remove TAG
```

`--progress summary` and `--progress quiet` keep context compact and print the last 80 lines only when the build fails. `GIT_SHA` and `BUILD_TIME` are passed automatically (checking `context` first, then the config directory).

## Safe environment variable management (never prints secrets)

```sh
dymini-panel env list shop/prod/api --json             # key names, set/empty status, length (NEVER values)
dymini-panel env list shop/prod/api --keys-only
dymini-panel env diff shop/prod/api --example .env.example --fail-on-missing
printf '%s' "$SECRET" | dymini-panel env set shop/prod/api API_KEY --stdin
dymini-panel env unset shop/prod/api OLD_KEY
dymini-panel env verify shop/prod/api API_KEY --stdin  # constant-time match without revealing saved value
```

## Everyday commands

```sh
dymini-panel logs shop/prod/api --since-deploy --container api        # healthcheck 200 noise hidden by default
dymini-panel logs shop/prod/api -n 50 --level error,warn --source app # valid sources: app, panel, proxy, cache, agent, system
dymini-panel logs shop/prod/api --all --format jsonl                  # valid levels: trace, debug, info, warn, error
dymini-panel cache purge shop/prod/api --path /index.html             # or --prefix /blog/ or --all
dymini-panel status --check --json                                    # Image store setup + live R2 test
```

Run any command with `--help` for its full options.

## Working through MCP

- **Preferred semantic tools** (returned by default for `agent-deploy` grants or `/mcp?mode=semantic`):
  `dymini_panel_whoami`, `service_list`, `service_inspect`, `service_deploy`, `service_rollback`, `service_restart`, `service_logs`, `service_env`, `service_images`, `service_deployments`, `cache_purge`, `db_overview`, `db_query`, `db_execute`, `stack_status`, `image_store_status`, `server_list`, `docs_search`, `docs_read`.
  All `service_*`, `cache_purge`, `db_*`, and `stack_status` tools accept `project/env/name` directly (not just UUIDs).
- **Raw route tools** (`get_v1_services`, `post_v1_services__id__deploy`, etc.) remain available on `/mcp` for full/custom grants.
- A tool the user did not grant returns a permission error. Say which permission is missing; do not try to work around it.
- Large results are truncated. Narrow with `limit`, `since`, `since_deploy`, `container`, `level`, or `exclude_health`.

## Rules of engagement

- **Look before you change.** Run `inspect` and `env diff --example` before deploying.
- **Ask before anything destructive or hard to undo**: deleting a project, environment, service, database, domain or image; restoring a backup; stopping a production service; rolling back; panel updates.
- Deploy and rollback affect live traffic. Confirm the target environment (`prod` vs `staging`) first.
- Secrets: environment variables can hold secrets. Never echo their values into chat, argv, logs, or repository files. Always prefer `env list`, `env diff`, and `env set --stdin`.
- When a command fails, read the error and search the docs before retrying. Do not loop on the same failing call.
- If something is not covered here or in the docs, say so rather than inventing a flag or endpoint.
