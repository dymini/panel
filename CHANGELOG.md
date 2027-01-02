# Changelog

What changes in each Dymini Panel release, written for the people who run it. **System → Updates** in the panel shows the entries of every release it is about to install, so each line should say what a person will notice, not which files moved.

Every change that someone can see or that changes how Dymini Panel behaves gets a line here in the same pull request. When a release is cut, `[Unreleased]` is renamed to the version and date and a new empty `[Unreleased]` is added on top. The release workflow publishes the section of the tag as the release notes and refuses to run when it is empty.

Sections: **Added** (new things), **Changed** (existing behavior), **Fixed**, **Security**, **Removed**. Earlier releases are listed on [GitHub Releases](https://github.com/dymini/panel/releases).

## [Unreleased]

### Changed

- **Newer libraries in the panel and the dashboard build.** Nothing to change on your side.

## [0.35.0] - 2027-01-02

### Security

- **Scoped API keys and agents can no longer approve a wider CLI sign-in.** A key or agent that was limited to some tools could approve a CLI login and receive a key with full access. The new key now gets at most the approver's permissions and stops working when the agent's approval is revoked. **After updating, open API tokens and delete any CLI key you do not recognize**: keys issued this way before the update stay valid.
- **Blocking a person in Access takes effect at once.** A blocked person's open sessions now end immediately. Before, a blocked Access administrator could keep managing people, and apps that check sessions through `introspect` still accepted them, for up to 12 hours.
- **Updated libraries with known vulnerabilities.** The dashboard and the mobile app no longer include the vulnerable versions reported for their libraries, except two behind the mobile app's chart drawing library. Those have no compatible fix yet, and the app does not use the affected parts. Passkey sign-in now uses OpenSSL 4.0, because OpenSSL 3.6 no longer gets fixes.

### Added

- **Security updates and feature updates are now separate.** **System → Updates** offers security updates (such as 0.35.1) in their own box, apart from feature updates (such as 0.36.0). You can install fixes right away and move to new features when it suits you.
- **Install only security updates automatically.** **Install automatically** now has three choices: **Off**, **Security updates only**, and **Security and features**. Panels that already installed updates automatically keep installing both. Agents and scripts can use `track: "security"` when applying an update and `auto_security_update` in the update settings.

### Changed

- **Newer libraries in the panel, cache and Dymini Edge.** This includes a new major version of the memory allocator in the cache and Dymini Edge. Nothing to change on your side.

### Fixed

- **Security checks finish on every page.** A page with accented or other non-English text could stop a check and leave it "running" for 30 minutes. Checks now also read only the start of each page.

## [0.34.0] - 2026-12-27

### Added

- **One-click `Apply env` for Compose stacks.** Added `POST /api/v1/services/{id}/stack/apply-env` (and **Apply env** buttons on **General** and **Environment**) to write `.env` and run `docker compose up -d --force-recreate --no-deps <main_service>` so updated variables take effect without restarting databases. Stack views now expose `env_dirty`, `env_updated_at`, and `last_deployed_at`.
- **Server-side `unused_variables` and 1-click Compose attach.** `StackView` now computes `unused_variables` while respecting `env_file: .env` (`uses_dot_env_file`), and inline Compose stacks can insert missing `${KEY}` entries directly into `main_service` via `POST /api/v1/services/{id}/stack/variables/attach` or the **Add to `<service>`** button.

### Changed

- **Clear `Restart` warning when env is dirty.** The Compose **Restart** button now states that it only restarts processes (including databases) without reloading `.env`, and prompts for confirmation if runtime environment variables changed since the last deploy.

## [0.33.0] - 2026-12-27

### Added

- **Compact semantic MCP tools and `Agent deploy` template.** Connect to `/mcp?mode=semantic` or choose the new **Agent deploy** permission template to expose 18 task-oriented tools (`service_list`, `service_inspect`, `service_deploy`, `service_logs`, `service_env`, `cache_purge`, `db_query`, `docs_search`, and more) instead of 200+ raw routes, while accepting `project/env/name` directly. **Agent deploy** blocks deleting projects/services, editing users/tokens/MFA/passkeys, backups, and panel updates.
- **Safe CLI environment variable commands (`dymini-panel env`).** Added `env list` (redacted keys, status, length only), `env set` (single-key upsert with `--stdin` support), `env unset`, `env diff --example <file> [--fail-on-missing]`, and `env verify --stdin`, plus `PATCH /api/v1/services/{id}/env/{key}` on the HTTP API.
- **Unified service inspection (`dymini-panel inspect <service>`).** New `GET /api/v1/services/{id}/inspect` endpoint and CLI command return running image tag and digest, latest deployment, domains/TLS/health URL, compose containers, redacted env keys, missing compose variables, and warnings in one call.
- **Global `--json` and `--format json|table|jsonl` output.** Supported across CLI read and write commands (`whoami`, `services`, `inspect`, `env`, `images`, `logs`, `status`, `build`, `push`, `deploy`, `rollback`, `restart`, `cache purge`, and `docs`).
- **Enhanced logs filtering.** Added `--container`, `--since-deploy`, `--exclude-health`, and `--all` on both `GET /api/v1/logs` and `dymini-panel logs`. Compose logs show component labels (`[app:api]`, `[app:db]`), noisy 2xx proxy `/health` access logs are hidden by default in the CLI unless `--all` or `--source proxy` is used, and `dymini-panel logs --help` now documents valid `--source` and `--level` values.
- **Post-deploy health verification, auto-rollback, dry-run, and top-level `rollback` / `restart`.** Added `--wait-health`, `--health-url`, `--health-timeout`, `--rollback-on-fail`, and `--dry-run` (with `--example` env diff and database-container warning) to `dymini-panel deploy` and `push --deploy`, plus top-level `dymini-panel rollback [<service>] [TAG]` and `dymini-panel restart [<service>]`.
- **Compact build progress and `checks_cwd`.** Added `--progress summary|quiet` (prints the last 80 lines only on failure), `--checks-cwd`, and `checks_cwd` in `dymini-panel.toml`. Stack deploy logs now list sorted redacted `.env` variable names instead of only a count.
- **Warning for unreferenced Compose environment variables.** The **Environment** tab now warns immediately (both while typing a variable key and with a banner/badge on saved rows) when a runtime variable is not referenced as `${NAME}` in `compose_yaml`, so containers never silently miss newly added variables.

### Changed

- **Build checks and Git SHA fallback clarity.** Local `checks` now run in `checks_cwd` or the directory containing `dymini-panel.toml` / `rudder.toml` rather than `context`, so monorepo configs work cleanly. Git SHA detection checks `context` first and falls back to the config directory.
- **Legacy `rudder` skill and config warnings.** `dymini-panel skills list` now displays version skew, and `dymini-panel skills install` warns about outdated pre-rebrand `rudder` skills (pass `--remove-legacy` to remove them). Config auto-detection checks `dymini-panel.toml` then `rudder.toml`, printing a stderr notice outside `--json` mode when using the legacy filename.

## [0.32.0] - 2026-12-23

### Added

- **Push large images through Cloudflare.** Update the panel before the CLI. Large archives upload in 50 MB parts with progress and automatic retries. Use `dymini-panel push --chunk-size-mb 25` to choose a smaller size (1–95 MB).

## [0.31.1] - 2026-12-20

**Updating from 0.31.0.** Open **System → Updates**, select **Check now**, confirm the release is verified, then choose **Update to 0.31.1**. Expect a brief dashboard interruption while the Panel restarts. No manual database migration, configuration change or certificate replacement is required.

### Fixed

- **Backup schedules.** The next run now shows a future time even when you open the job just as a scheduled run starts.
- **Docker controls.** Starting an already running container or stopping a stopped one succeeds without restarting it. Image inspection, export and rollback use the updated Docker client.
- **Certificate compatibility.** Panel, agent and Edge continue to generate P-256 keys after the TLS library update. Existing certificates and agent registrations need no changes.

## [0.31.0] - 2026-12-16

### Added

- **Update another primary from one dashboard.** In **System → Updates**, select an older online primary to bring it to this dashboard’s signed version. For nodes older than 0.31.0, run the command shown on the selected Docker host once. Future updates need only the dashboard.

## [0.30.1] - 2026-12-14

### Security

- **Removed an outdated RSA library.** The panel now resolves only the patched RSA library for CVE-2023-49092. Existing Git deploy keys continue to work. Building from source now requires Rust 1.94 or newer.

## [0.30.0] - 2026-12-14

### Added

- **Automatic parallel database HA when a new primary node joins.** When a second (or additional) primary node comes online in the cluster, eligible managed PostgreSQL, MySQL, MariaDB, and Redis databases are automatically converted to parallel high-availability mode with live streaming standby replicas running on peer primary nodes over the authenticated cluster tunnel (`/mcp/api/v1/cluster/service-db-tunnel/{id}`). Operators can view per-node replication state and lag, toggle cluster-wide auto-HA or opt-in automatic failover under **Servers → Dual-primary cluster**, override HA per database under **Database → General → Parallel database HA**, and promote a healthy standby to primary with one click. All controls are available on the HTTP API and MCP under the `system` and `databases` scopes.
- **Convert Compose stack databases directly into HA-ready managed database services.** Extracting a connected PostgreSQL, MySQL, MariaDB, or Redis component from a Compose stack (`GET/POST /api/v1/services/{id}/stack/databases/{component}/extraction`) now checks parallel HA eligibility, supports an optional `enable_ha` flag in the UI and API/MCP to enable parallel standby replication immediately after extraction (or follow the cluster's `auto_database_ha` policy automatically), and attaches the existing container to the panel proxy network without restarting it so existing Compose applications keep their hostname and connections uninterrupted.
- **Automatic zero-downtime rollback for failed HA database conversions.** Database HA conversions now track their transition lifecycle (`converting`, `active`, `rolled_back`). While converting, the original primary container stays online and untouched. If primary preparation fails, a standby reports an error, or replication does not reach `streaming` within 180 seconds, Rudder records the exact error (`ha_last_error`), automatically reverts the database to single-database standalone mode without downtime, cleans up peer standby and bridge containers, and surfaces a **Retry HA conversion** action in the UI and API/MCP.
- **Database HA promotion and replication safety guards.** Standby promotion now requires the target standby to be actively `streaming` (`409 standby_not_ready` otherwise), verifies the engine promotion command succeeds, stops the demoted primary container (keeping its volume intact) to prevent split-brain, preserves promoted primary status across container restarts, passes database credentials via environment variables (`PGPASSWORD`, `MYSQL_PWD`, `REDISCLI_AUTH`), and validates `wal_level`, `max_wal_senders`, and `log_bin` on primaries.

## [0.29.1] - 2026-12-13

### Fixed

- **Join nodes through a Cloudflare Tunnel after closing public ports.** Agent and primary install commands use the configured HTTPS panel domain when the original install URL uses HTTP. New primaries keep the HTTPS address for the database bridge unless you set a separate bridge URL.

## [0.29.0] - 2026-12-13

### Added

- **Dual-primary active-active cluster sharing one Cloudflare Tunnel.** Run two or more full Dymini Panel primary nodes in parallel using the exact same Cloudflare Tunnel token so Cloudflare automatically load-balances and fails over incoming traffic across every primary node. Deploy the second primary node with a single generated command (`curl -fsSL https://<panel>/mcp/install-primary.sh | sudo sh -s -- --server … --token …`) from **Servers** or **Security → Cloudflare → Tunnel & connectors**. Both zero-config PostgreSQL tunneling over HTTPS/WSS (`dymini-panel-server db-bridge`) and direct shared PostgreSQL URLs are supported. Primary nodes automatically coordinate via PostgreSQL leader election (preventing duplicate backups, alerts, and rollups), synchronize routes and `cloudflared` connectors, support opt-in **Active-active primary replication** for application services so both nodes serve app traffic locally, and support peer origin forwarding with loop protection (`X-Dymini-Peer-Hop`) for single-node services. All cluster and replication controls are available on the HTTP API and MCP under the `system` and `catalog` scopes.

## [0.28.0] - 2026-12-13

### Added

- **Verify backups directly from S3 storage repositories.** Browse any configured S3 destination under **System → Panel backups → Verify from storage** or **Storage → S3 destinations**, select any stored backup object (including orphaned backups or archives from another server), and run a non-destructive integrity check covering SHA-256, authenticated decryption, decompression, archive contents, settings JSON, and `pg_restore --list`. Completed archive and database backup runs also now include a **Verify** action, and all verification operations are exposed on the API and MCP under the `backups` scope.
- **Custom passphrase verification override.** Panel backup copies and storage objects can be verified with a one-off passphrase without modifying the backup job's stored passphrase.

### Fixed

- **Panel backup verification status display and readiness checks.** Fixed a status mismatch (`passed` vs `succeeded`) that caused **System → Panel backups** to keep showing verified remote copies as unverified with a warning badge and `0` verified copies even after verification succeeded. The readiness check now prioritizes full-panel database copies, shows clear non-contradictory labels, and filters verified copies properly.
- **Backup runs with spaces or non-ASCII job names.** Backup job and service names containing spaces or Unicode characters are now safely sanitized into ASCII S3 object keys instead of failing at backup runtime.
- **Stuck backup runs and verifications after panel restarts.** Interrupted backup runs and verifications left in `queued` or `running` state across a restart are now automatically recovered on startup so scheduled jobs and verification actions are never permanently blocked.
- **Panel backup verification reliability and diagnostics.** Verification now uses a session advisory lock instead of holding a long-lived idle PostgreSQL transaction, reports exact download/decryption/missing-entry/`pg_restore` errors, automatically verifies panel copies when `verify_after_upload` is enabled, batches database and S3 destination lookups in inventory, and fixes a column-name bug (`consistency_spec`) when updating plugin backup hooks.

## [0.27.0] - 2026-12-10

### Added

- **Static HTML pages.** Publish pages on separate hostnames or as slugs under one shared hostname, with direct or Cloudflare routing, TLS, and Cloudflare Tunnel support. Manage them from **Network → Static pages** or the API and MCP. The panel uses internal port 8082 for the static origin; if it conflicts, set `DYMINI_PANEL_STATIC_ORIGIN_PORT` to an unused port.

## [0.26.0] - 2026-12-07

### Changed

- **Faster Dymini Edge hot path, TLS session resumption, and async access logging.** Dymini Edge now uses `mimalloc`, zero-allocation request/body dispatch, direct ALPN HTTP/1.1 and HTTP/2 handling with tuned flow-control windows, persistent TLS 1.3/1.2 session tickets across route reloads, non-blocking batched JSON access logging (with `--access-log all|errors|sample:N|off`), a bounded keyed-HMAC Basic Auth verification cache (also shared with the Cloudflare Tunnel proxy), and a separate `dymini-edge-switch` helper binary for a smaller proxy footprint.
- **Sharded upstream connection pool, async DNS cache, and `SO_REUSEPORT` listeners in Dymini Edge.** Replaced the global upstream pool lock with a 32-shard LIFO HTTP/1.1 & HTTP/2 connection pool keyed directly by upstream target (up to 1,024 idle connections per upstream), added a 3-second single-flight DNS cache with instant connect-error invalidation for rolling container deploys, and enabled multi-listener `SO_REUSEPORT` with an 8,192 listen backlog and TCP keepalive.
- **In-process GCRA rate limiting, Access bypass short-circuiting, faster panel gate, and native HDR latency metrics.** Dymini Edge now evaluates published rate-limit rules directly in-process using a bounded lock-free GCRA table, short-circuits Dymini Panel Access bypass paths without calling the panel, forwards only minimal headers on Access checks, and exposes an optional internal `--metrics-listen` endpoint (`/metrics` Prometheus and `/stats` JSON with HDR p50/p95/p99 latency histograms). The panel's edge gate also caches its gate secret in memory, bounds rate-limit buckets against IP floods, and batches blocked-request inserts asynchronously.
- **Zero-hop in-process L1 HTTP cache in Dymini Edge and 64-shard `dymini-panel-cache` server.** Dymini Edge now supports an optional `--cache-rules` (`--cache-memory-bytes`) in-process 64-shard L1 HTTP cache with zero-copy `Bytes` hits, hot-reloaded `cache/rules.json`, direct origin forwarding on misses/bypasses, and `POST /cache/purge` on the internal metrics listener. The standalone `dymini-panel-cache` server also upgrades to 64 memory shards, dynamic worker threads (`--threads`), `ArcSwap` rules, lock-free atomic counters, in-process DNS caching, and `mimalloc`.
- **Thread-per-Core shared-nothing runtime and Profile-Guided Optimization (PGO) for Dymini Edge.** Dymini Edge now runs a dedicated `current_thread` Tokio event loop per pinned CPU core (automatically respecting Linux CPU affinity and cgroup v1/v2 quotas, with `--workers` and `--no-pin` overrides), worker-private route snapshots and upstream pools, Linux `TCP_DEFER_ACCEPT`, tuned HTTP/1.1 & HTTP/2 buffers, and automated PGO static musl release builds for Linux x86-64. Standalone routes using in-process rate limiting without Dymini Panel Access no longer require remote gate credentials.

### Fixed

- **Dymini Edge container OOM protection and open-file limit.** Production `dymini-edge` containers now receive `oom_score_adj = -900` and a 65,536 `nofile` limit matching control-plane protection rules.

## [0.25.1] - 2026-12-05

### Fixed

- **Login MFA form and dropdown layout on narrow screens.** Prevent the `/login` MFA code input and select dropdown menus from overflowing horizontally out of their containers or off the left edge of the screen.

## [0.25.0] - 2026-12-05

### Added

- **Proxy latency and container metrics.** **Statistics**, **Overview**, and the stats API/MCP tool now track p50, p95, and p99 proxy request latency, rank services by p95 latency, and report dedicated CPU and memory usage for the active proxy container (`dymini-edge` or Traefik).

### Fixed

- **Dymini Edge direct access log summaries.** **Logs** now formats direct requests handled by Dymini Edge as `METHOD host/path → status (duration ms)` instead of displaying `request`.

## [0.24.2] - 2026-12-05

### Fixed

- **Dymini Edge preflight on upgraded servers and stopped routes.** Attach the Edge preflight probe to all Docker networks Traefik uses (including legacy `rudder-proxy` stacks) and require only control-plane and currently listening upstreams before handover so stopped or unroutable services do not block switching.

## [0.24.1] - 2026-12-05

### Fixed

- **Dymini Edge availability after upgrading from older panels.** Re-verify the running release's signed manifest from GitHub when stored update history predates Dymini Edge, and keep future release manifest fields intact across self-updates.

## [0.24.0] - 2026-12-05

### Added

- **Try Dymini Edge Beta.** Switch a server from Traefik to the Rust proxy under **System → Edge proxy**. Dymini Edge reuses existing TLS certificates, and the server waits for the new routes to answer before confirming the handover. If the checks fail, the server restores the previous proxy.

## [0.23.0] - 2026-12-04

### Changed

- **Cloudflare Tunnel traffic skips Traefik.** Published domains use the panel's Rust proxy over the private Docker network, with connection reuse and streaming for upstream requests. Existing tunnels switch automatically on startup, and Direct domains continue to use Traefik. Restarting the panel briefly interrupts tunnel traffic.

## [0.22.1] - 2026-12-04

### Fixed
- **Passkeys work on HTTPS panel domains behind a proxy or tunnel.** You can register and use passkeys on your configured domain even when the panel's own SSL is off or the installer left an HTTP URL in the environment.

## [0.22.0] - 2026-12-04

### Added
- **Connect Compose databases without copying passwords.** The panel detects PostgreSQL, MySQL, MariaDB, MongoDB, and Redis credentials from the running container, tests the login, and saves the password securely.
- **Extract a database from Compose.** Move a running PostgreSQL, MySQL, MariaDB, MongoDB, or Redis database to its own service while keeping the same container, storage, network addresses, credentials, and chart history. Update the node agent before using extraction on a remote server.
- **Monitor MongoDB in the web dashboard.** See connections, operation rates, resident memory and database size for standalone and connected Compose instances.
- **Find and compare databases in one place.** Projects → Databases lists standalone and connected Compose databases with their latest connections, throughput, size or memory, and cache hit ratio.

### Fixed
- **Clearer PostgreSQL health charts.** Transaction throughput includes rollbacks, and the longest query and waiting lock counts appear on separate charts.

## [0.21.1] - 2026-12-03

### Security
- **Archive extraction libraries were patched.** The `zip` crate that unpacks the bundled API documentation during the panel build is now 9.9.0, closing a critical parser-differential advisory ("Zip Cloaking") that can bypass extraction safeguards and overwrite arbitrary files, plus advisories for arbitrary file writes outside the extraction directory, memory exhaustion through unbounded symlink targets, a legacy-decoder denial of service, and an AES integrity-check bypass (CVE-2026-115905, CVE-2026-115906, CVE-2026-115907, CVE-2026-115908, CVE-2026-115909).
- **Front-end routing libraries were patched.** The web console now uses React Router 7.18.7, closing high-severity advisories for an unauthenticated denial of service during server-side rendering and prototype pollution in the turbo-stream deserializer (CVE-2026-139995, CVE-2026-139996).

### Changed
- **Updated the WebSocket tunnel library.** The agent-to-panel tunnel and the log/terminal streaming use tokio-tungstenite 0.30. No behavior change is expected; connections work as before.

## [0.21.0] - 2026-12-02

### Added
- **Switch PostgreSQL databases in the console.** Choose a database on the same instance to view its health, browse its tables, or run SQL. API and MCP callers can list databases and select one for each request.

### Changed
- **Edit a Compose database connection in place.** Change the database name, username, or port while keeping console settings and the saved password when the password field is left blank.
- **Compose PostgreSQL connection suggestions.** The setup form prefills the database name and username from literal `POSTGRES_DB` and `POSTGRES_USER` values in the Compose service.

## [0.20.0] - 2026-12-01

### Added
- **Database console for Compose stacks.** Connect an existing PostgreSQL or Redis service in a stack to view health charts, browse data, and run read-only queries. The connection and charts follow the service across redeploys.
- **Expand Compose stacks in Projects.** Browse the services in each stack and open their logs or database console directly from the project.

## [0.19.1] - 2026-11-29

### Fixed
- **No leftover probe containers.** If the panel stopped while a health scan or disk analysis was running, its temporary `dymini-panel-probe-…` container stayed behind. The panel now records every probe it starts and removes leftovers shortly after it starts again (remote servers as soon as their agent reconnects).

## [0.19.0] - 2026-11-29

### Added
- **System → Health check.** Every server is scanned automatically every 12 hours (and on demand) for operating system support (end of life or ending soon), waiting security and package updates, reboot required, full filesystems and inodes, read-only filesystems and busy disks, together with an outdated panel, agents or cache. The scan runs in a short-lived read-only container without network and never changes the host.
- **Disk analysis.** The health check shows each server's filesystems and disks (size, free space, inodes, I/O) and lists the largest folders below any path so you can find what fills a disk.
- **S3 destination details.** Each S3 destination shows the jobs using it, stored backups and size, 30-day success ratio, last success and failure, bytes written per day, a bucket usage count with the largest objects, and an object browser where administrators can delete objects.

### Fixed
- **Backing up now shows the run.** **Back up now** (service backups) and **Run now** (System → Backups) open a drawer with the run's status and live log right away, instead of starting silently.
- **The "Latest remote copy verified" check clears after a successful verification.** It now looks at every copy of the newest panel backup (all destinations), so verifying any of them passes the check.

### Changed
- **The panel runs as root again.** It manages the whole server (Docker, host files, backups, edge services), so it now runs with full rights and no longer fails on permission errors for files written by older versions or other tools. Set `DYMINI_PANEL_RUN_AS=dymini-panel` on the panel container to keep the unprivileged user from 0.16.1. Nothing to do on upgrade.
- **Quicker backup job setup.** A new backup job starts with a suggested name and, when you have a single S3 destination, that destination already ticked; timezone and compression moved under **Advanced options** with their defaults (your browser's timezone, zstd level 3), so a daily backup needs only the schedule and retention.

## [0.18.1] - 2026-11-29

### Fixed
- **Cache updates no longer roll back with "Permission denied".** Since 0.16.1 the panel rewrote the cache rules and admin token readable only by itself, so a newly started `dymini-panel-cache` (which runs as its own user) could not read them and every cache update rolled back to the old version. Those files are now shared with the cache's group, and a cache update repairs their permissions before swapping the container. If a cache update rolled back before, update the panel first, then run the cache update again.

## [0.18.0] - 2026-11-28

### Added
- **Database console API for Postgres, MySQL, MariaDB and Redis.** Browse tables, columns, indexes and rows, run read-only queries and query plans, run change scripts (in one transaction when the engine allows it), scan and read Redis keys, run Redis commands, list sessions and cancel or terminate them — all through the database's own client inside its container, so remote servers work and no port has to be opened. Destructive statements (DROP, TRUNCATE, ALTER … DROP, DELETE/UPDATE without WHERE, FLUSHALL) are refused until confirmed, and client commands that could reach the container's shell or files are always refused.
- **Database insights.** One call checks a database for missing, unused, duplicate or invalid indexes, foreign keys without an index, tables without a primary key, dead rows, long-running or blocked sessions, low cache hit ratio, connection and memory limits, failed persistence and slow queries, and gives each finding a suggested fix to review and run.
- **Per-database agent access.** Each database has an agent access setting — off, read (default) or read and write — that bounds what AI agents and the iOS app may do with its data, on top of their approved scopes. Agents can lower it but never raise it, and every change and every write is recorded in the audit log.
- **Database console in the web dashboard.** Database services have a new **Database** section: **Health** (headline numbers and charts for connections, throughput, reads and writes, cache hit ratio, size or memory), **Console** (SQL or Redis commands, with read and apply buttons, query plans and recent statements), **Data** (tables, columns, indexes and paged rows, or a Redis key browser), **Insights** (findings with a fix you can open in the console), **Sessions** (cancel a statement or close a session) and **Agent access**.
- **Database screens in the iOS app.** A database service now opens a **Cơ sở dữ liệu** screen with headline numbers, an insights summary and area charts (connections, operations, reads and writes per second, cache hit ratio, size or memory, keys, long queries) over 1 hour to 7 days, plus SQL and Redis consoles, a table and key browser, insights with suggested fixes, sessions with cancel, and the agent access setting. The app follows the database's agent access like any agent.
- **Database health history.** Running databases now record connections, throughput, reads and writes per second, cache hit ratio, size or memory, keys, long queries and lock waits every 30 seconds, available as `db_*` metrics for charts.

### Changed
- **AI agents see request body fields.** MCP tools now publish the JSON schema of their request body (field names, types and descriptions) instead of only its name, so agents make fewer malformed calls.

## [0.17.0] - 2026-11-28

### Changed
- **Reorganized the web dashboard sidebar into a 2-tier hierarchy.** Replaced the 26 flat sidebar entries with 9 top-level domains (`Overview`, `Projects`, `Infrastructure`, `Observe`, `Storage`, `Network`, `Security`, `Access & IAM`, and `System`) with expandable Level-2 sub-menus, contextual in-page section sub-navigation, breadcrumbs, and full backward-compatible redirects for legacy URLs.
- **Split Security into dedicated sub-pages for Rate limits, Cloudflare, SSL & TLS, and Exposure checks.** Rate limits now have their own full management screen supporting host, path prefix, HTTP methods, burst, IP/header key selection, enable/disable toggles, editing, deletion, and 24-hour block telemetry; Cloudflare Zero Trust is organized into focused tabs (`Account & zones`, `Tunnel & connectors`, `Publish domains`, `Access & SSH`, `Readiness`).
- **Separated Panel Backups into a dedicated `System → Backups` sub-page.** Moved scheduled panel backups, remote copy inventory, verification, and on-demand recovery downloads out of the main System page into `/system/backups`, adding an automated 7-point backup readiness checklist (`pg_dump`, S3 destinations, active schedules, freshness, failing streak, encryption, and latest-copy verification) plus filterable remote copy management.

### Fixed
- **Keep Cloudflare tunnels and panel routes online during Rudder → Dymini Panel migration.** `install.sh` now attaches the renamed `dymini-panel-traefik`, `dymini-panel`, and `dymini-panel-cache` containers to the legacy `rudder-proxy` network with their pre-rebrand DNS aliases (`rudder-traefik`, `rudder`, `rudder-cache`), preventing 502 outages for existing `rudder-cloudflared` tunnel replicas and migrated Traefik dynamic routes.

## [0.16.1] - 2026-11-28

### Fixed
- **Installers verify signed releases properly.** Fixed `install.sh` and `install-agent.sh` rejecting valid release signatures when the release workflow substituted the minisign public key placeholder into both the key assignment and the unreplaced-placeholder guard check.

### Security
- **The panel server process now runs as a dedicated non-root user.** The container entrypoint performs ownership migration once, grants Docker access through the socket's numeric group instead of root, shares only the cache control files needed by the panel, and then drops to uid/gid 10001 before starting `dymini-panel-server`.
- **Notification egress now blocks internal-network SSRF by default.** Webhook and custom Telegram endpoints may not resolve to loopback, private, link-local, metadata, multicast, or other non-public addresses unless the operator explicitly sets `DYMINI_PANEL_NOTIFICATION_ALLOW_PRIVATE=true` for a trusted internal endpoint.
- **Pull-request previews no longer inherit service secrets.** Preview copies start without production environment variables or build secrets so unreviewed same-repository pull-request builds cannot exfiltrate them; add preview-specific values only when they are safe for that trust level.
- **CLI sign-in request creation is rate limited.** Unauthenticated browser/device login starts are limited per client IP and the number of waiting requests is capped, so the panel database cannot be flooded with disposable authorization rows.
- **Dependency review no longer keeps repository credentials after checkout.** The pull-request dependency scan now uses a read-only checkout without persisted GitHub token credentials.

## [0.16.0] - 2026-11-28

### Changed
- **Redesigned web dashboard, observability suite, and iOS app with a unified precision design system.** Both the web console and the Expo iOS app now share Dymini Panel's Warm Obsidian / Warm Paper + Deep/Sage Pine visual language with zero decorative clutter: hairline-divided metric ledgers, single-row multi-tab live telemetry charts cross-filtered by server selection, a unified Services & Workloads operations table with inline CPU/RAM meters, a collapsible desktop sidebar with live alert/load/server badges, and an Apple HIG inset-grouped iOS experience across sign-in, overview, services, backups, statistics, load guard, and system settings with haptic feedback.
- **Rudder is now Dymini Panel.** The product, the CLI (`rudder` → `dymini-panel`), the project config (`rudder.toml` → `dymini-panel.toml`), environment variables (`RUDDER_*` → `DYMINI_PANEL_*`), cookies, containers, images and internal database objects were all renamed; the panel image is now `ghcr.io/dymini/panel` and the updater/installers download from the `dymini/panel` GitHub repository. **In-panel updates cannot cross this release**: a panel running Rudder rejects the rebranded release format, so upgrade once by re-running `install.sh`; after that, updates install themselves from the panel again as usual. The install scripts migrate in place: they stop the old `rudder*` containers, copy `/etc/rudder` and `/var/lib/rudder` into the new locations, keep using the existing postgres volume, and bridge Traefik onto the old `rudder-proxy` network so already-deployed services keep their routes until their next deploy, so no data or traffic is lost. Backups taken before the rebrand still restore (both `rudder-panel-backup` archives and old settings exports are accepted), containers deployed before the upgrade keep streaming logs and metrics until their next deploy, and already-enrolled agents keep their sessions — the panel still serves the pre-rebrand agent protocol, so agents update themselves over it as usual. Webhook deliveries and Dymini Panel Access forward-auth send both the new `X-Dymini-Panel-*` and the old `X-Rudder-*` headers during the transition. The panel still honors pre-rebrand `RUDDER_*` environment variables when their `DYMINI_PANEL_*` successor is unset, so carried-over containers and hand-written compose files keep their settings. Manual steps on upgrade: update `RUDDER_*` variables in pipelines and secrets at your own pace (the CLI keeps reading `rudder.toml` project configs and the pre-rebrand `~/.config/rudder` login token, so neither needs an immediate rename), re-point Prometheus scraping at the renamed `dymini_panel_*` metrics, and sign in again — the renamed session cookie signs everyone out once. Sign-in callback URLs are generated by the panel at runtime, so no external reconfiguration is needed for them.

### Security
- **Mobile build dependencies were patched.** The Expo fingerprint toolchain now uses a fixed minimatch release, closing a glob-pattern denial-of-service advisory in dependency scanning.
- **Installers now verify signed release metadata before trusting downloads.** Agent installers validate `SHA256SUMS.minisig` before checksums, and panel installation pulls the image digests pinned in the signed `release.json` instead of mutable tags.
- **The cache container no longer runs as root.** It uses a dedicated numeric user, and installers grant that user access only to the cache data directory; the panel still requires broader access because it manages the Docker socket and host-mounted state.
- **Core runtime, URL and platform libraries were patched.** Dymini Panel now uses fixed tokio, url and rustix releases for task exhaustion, userinfo serialization and memory-corruption advisories.
- **Cryptographic signing and session-cookie libraries were patched.** GitHub App signatures, Cloudflare Access verification and encrypted cookies now use fixed RSA, bigint, constant-time utility, SHA-2/HMAC and cookie releases.
- **Compression libraries were patched.** Backup, image and cache compression now uses fixed zstd releases for memory-safety, stream-reuse and allocator-failure advisories.
- **SMTP delivery libraries were patched.** Notification and Dymini Panel Access email sending now uses a fixed lettre release for SMTP injection, malformed-response and memory-exhaustion advisories.
- **TLS and certificate-verification libraries were patched.** Dymini Panel now uses fixed rustls, webpki and root-certificate releases for TLS session, certificate-chain and trust-store advisories.
- **The example development master key can no longer be used by accident.** `.env.example` now contains a placeholder instead of a valid published key, and the panel refuses that old example key at startup; generate a real key with `openssl rand -hex 32`.
- **The iOS app refuses cleartext panel addresses.** Mobile sign-in now requires HTTPS except for localhost development, so API tokens and OAuth tokens are not sent over plain HTTP to a remote panel.

### Fixed
- **Keep the edge cache running on patched runtimes.** The cache proxy libraries were updated so their proxy and admin listeners remain compatible with the fixed Tokio runtime.

### Added
- **Control the panel from an iPhone.** A new Expo iOS app in `app/` signs in through the panel's OAuth consent (the same grant AI agents use, revocable under Admin → AI agents) or an API token, and operates the panel over the `/mcp/api/v1` machine API: dashboard and server metrics, service deploy/start/stop/restart, container logs, environment variables, domains, compose stack actions, backup jobs and panel updates. The `.github/workflows/ios.yml` workflow builds it on a macOS runner and publishes simulator and device artifacts, signing and uploading to TestFlight automatically on every push through fastlane with the App Store Connect API key.
- **Full panel control from the iOS app.** The app now covers everything the web dashboard does: create projects, environments and services (application, Docker image, database, compose stack), delete and roll back services, manage servers and builders (jobs, cache prune, pause), load guard and build queue, traffic statistics, global panel logs, audit log, global domains and TLS certificates, Docker registries, git providers, Dymini Panel Image store, edge cache policies, one-click templates and plugins, panel users, Dymini Panel Access identities/departments/ranks, security findings and scans, Cloudflare tunnel and zones, and S3 backup destinations.

## [0.15.0] - 2026-11-24

### Fixed
- **Fixed the Domains screen crashing in the iOS app.** Panel and Dymini Panel Access pseudo-domains have no service attached, which crashed the screen with 'Cannot read property slice of null'; these entries now render cleanly and hide service-only actions.
- **Fixed iOS app crashing when opening screens from the System tab.** The log and compose viewers used the `monospace` font family, which does not exist on iOS; the app now uses Menlo on iOS. A new error boundary also shows a readable error screen instead of closing the app if any screen ever fails to render.
- **Add build hosts and remote servers to a panel reachable only over HTTPS.** When the agent gRPC port is unreachable — for example behind a Cloudflare Tunnel with every inbound port closed — enrollment, the installer download and the agent session itself run through the panel's HTTPS address under `/mcp` (the session is piped over a WebSocket at `/mcp/api/v1/agent/tunnel`, still end-to-end mTLS). No flag is needed; Cloudflare Access's agent bypass must stay on when Zero Trust is enforced.

## [0.14.0] - 2026-11-24

### Added
- **Choose where each Git app builds.** Source settings now expose panel, automatic or specific-host placement, fallback, image tests and deadlines, with Vietnamese guidance. Queued deployments display their waiting reason without opening the logs.
- **Manage build hosts from the panel.** The new Builders page shows live connection, jobs and cache usage, provides copyable setup commands, and lets operators control capacity, draining and confirmed cache cleanup. Existing remote servers can enable builder mode from Servers.
- **Manage enrolled build hosts through the API and MCP.** Create builders without workloads, enable builder mode on existing remote servers, control capacity and draining, inspect jobs and caches, and clear or prune caches. Git source settings now expose placement, fallback, image tests and deadlines. Assigning a workload to a builder also makes it a deploy target.
- **Install and inspect builder agents.** `install-agent.sh --builder --no-edge` can install Docker and Buildx on Debian/Ubuntu, with optional pinned Nixpacks. Builder storage stays below the agent data directory, and `dymini-panel-agent status [--json]` reports enrollment, connection, capabilities, jobs and cache usage without exposing credentials.
- **Build Git apps on enrolled build hosts.** The panel can schedule concurrent, architecture-compatible builder jobs, stream their logs and relay tested images into normal health-checked deployment. Builder slots, draining, cache affinity, waiting/panel fallback and one disconnect retry are enforced; existing services still build on the panel.
- **Prepare agents for off-panel builds.** The build-host foundation adds opt-in builder settings and agent operations for tested builds, streaming logs and bounded local build caches. Existing services still build on the panel; the panel UI follows in a later update.

### Fixed
- **Keep agent updates reliable during builds.** Agents finish syncing and closing the downloaded binary, then briefly retry if another starting process temporarily keeps it busy. Other execution failures still stop the update.

## [0.13.0] - 2026-11-24

### Added
- **Manage multiple Cloudflare zones in one account.** Discover zones with the connected token and enable only the zones Dymini Panel should manage. Cloudflare settings now lists zone status and controls; Domains shows and filters by zone. The existing zone stays enabled on upgrade; other discovered zones start disabled. Tokens need Zone Read plus DNS Edit for each enabled zone.

### Changed
- **The iOS app has a redesigned control-room interface.** Sign-in, the dashboard, server metrics, cards, badges, inputs and the tab bar now use a polished dark iOS-style visual system with clearer operational status.
- **Use Access across enabled Cloudflare zones.** The login portal and panel Access application can use any enabled zone in the connected account, with hostname-specific readiness diagnostics before closing public ports.
- **Publish DNS safely across zones.** Domains resolve to their most-specific known zone, with no fallback past a disabled or inaccessible child zone. DNS errors are reported per zone and hostname; working tunnel routes and DNS records survive discovery loss or disabled zones, and cleanup uses the zone where each record was written.

### Fixed
- **Avoid false Cloudflare busy errors when saving domains.** Completed DNS reconciliation and tunnel publication release their mutation lock before the next routing phase starts. Genuinely overlapping changes still return a busy response.
- **Finish Access sign-in on app hostnames.** Service-host callbacks now exchange the one-time code instead of loading the panel, set a Secure host-only cookie, and return to the original path. Invalid, expired, replayed or wrong-host codes do not create a session.
- **Explain Cloudflare-protected shared login portals.** Access settings and tunnel readiness warn when the portal shares the panel hostname protected by Cloudflare Access. Use a dedicated portal hostname and update its DNS/tunnel route, Turnstile allowlist and Google callback; no administrative routes are automatically bypassed.
- **Show every authorized app hostname.** The Access portal now lists all domains, including gated preview domains, for allowed services and plugins instead of only one hostname. Department descendants and exact-rank grants use the same authorization rules as the gate; stopped apps remain listed and disabled Access policies stay excluded.

## [0.12.1] - 2026-11-23

### Fixed
- **Keep plugin dashboards protected through Cloudflare tunnels.** Route publication now reconciles existing plugin Access flags and manifest paths with the enforced service policy, including upgrades; service and plugin toggles stay synchronized, and publication errors are returned and recorded on the install instead of silently succeeding.
- **Diagnose unreachable Access login portals.** Tunnel readiness now blocks closing public ports when the configured portal is not published, with guidance for out-of-zone hosts. New out-of-zone portal settings are rejected while a tunnel is active, and panel-host login redirects use HTTPS when published through the tunnel.

## [0.12.0] - 2026-11-23

### Added
- **Inspect and verify Dymini Panel backups.** System now lists scheduled panel backup settings and managed destination copies with size, version, contents, download, per-copy deletion, run-now and stored verification results. Verification checks SHA-256, authenticated decryption, archive structure and `pg_restore --list` without executing SQL or changing the live panel.
- **Know when panel recovery protection needs attention.** Statistics and System show the last full-panel backup, its age, failing streak and warnings when no schedule is configured or two scheduled occurrences pass without success. Existing alert channels can subscribe to `backup.panel_health` or `backup.*`; health alerts are deduplicated for 24 hours while unchanged.
- **Protect plugin dashboards automatically.** Dockside installs and updates enable Dymini Panel Access by default, preserving existing allow rules and bypassing only declared bearer-authenticated agent API prefixes. Plugin settings can disable protection; Access sign-in must be configured first. Older Dockside releases keep health behind Access until 0.2.2 adds bearer authentication there.
- **Manage and safely restore plugin backups.** Plugin settings show attached jobs, destinations, schedules, retention, run sizes, durations and logs, with run-now and schedule/retention editing. Restores stop the service, save a separate full safety copy, replace the data volume, restart and health-check; failures automatically restore the safety copy. Dockside 0.2.2 adds a checkpoint pre-hook before normal stopped-service backups.
- **Secure your account with passkeys or email codes.** Register and name several passkeys from Account, use one as your second factor or sign in without a password, and opt into email verification using the existing Access mail provider. Security-method removal requires your password and a current factor; the controls and sign-in flows include Vietnamese translations.
- **Explore global Dymini Panel statistics.** A mobile-friendly Statistics page near Monitoring, plus a monitoring API and MCP overview, combines network and request traffic, 5xx rates, server resources, service rankings, deployments, backups, disk usage, restart estimates, alerts, MCP usage, and resource counts across selectable time ranges. The page includes charts, operational KPIs, linked service rankings and Vietnamese translations.
- **Monitor AI activity.** The MCP page and monitoring API/MCP tools provide filterable call history, usage charts, per-client counts, error and denied rates, p50/p95 latency, and each grant's last tool use, with Vietnamese translations. Records retain no arguments or secrets and are pruned after 30 days; calls do not execute if their initial activity record cannot be saved.
- **Choose exactly which tools an agent may use.** OAuth consent offers expandable permission groups and individual tools. Edit approved clients later; changes immediately affect tool discovery, calls, and delegated API keys.
- **Let agents create bounded API keys.** MCP token creation, listing, and revocation use auth permissions. New keys record their creating client, return their secret once, and cannot exceed the creating grant; later grant restrictions and revocation also apply to them.
- **Inspect and manage tunnel connectors.** Cloudflare settings, the API and MCP show connector connections, local replica versions and digests, current and latest releases, manual release checks, and rolling-update progress, with separate errors when one source is unavailable. Replica changes and removal are disabled while an update is running.
- **Update tunnels one connector at a time.** Rolling updates start a connected replacement before retiring each old replica, including on single-replica tunnels; progress and failures remain visible. Managed images are version-pinned, while `DYMINI_PANEL_CLOUDFLARED_IMAGE` keeps precedence.
- **Choose how each domain is reached.** Service domains can opt in to Cloudflare tunnels or proxied DNS to their server's public IP. New domains default to direct routing; an upgrade preserves existing tunnel domains. Switching back to direct or deleting a domain cleans up only Dymini-Panel-managed records, and direct domains warn when closed public ports would make them unreachable.
- **All your domains in one place.** The new Domains page lists service, stack, panel, and Access hostnames with their servers, routing, TLS and DNS checks. Re-check DNS, change routing, or remove a service domain without opening each service.

### Fixed
- **Naming errors explain how to fix them.** Invalid resource names, domains, database identifiers, and other labels now describe their naming rules instead of a generic rejection. Resource-name forms show the same guidance in English and Vietnamese, and duplicate names remain clearly identified.

## [0.11.1] - 2026-11-22

### Fixed
- **Logs fit mobile screens.** Log lines, metadata, and long hostnames wrap inside their viewers; filters and touch controls stay accessible, backup runs stack on narrow screens, and log panes adapt to the available height.
- **Tunnel domains publish automatically.** Connecting a Cloudflare tunnel now publishes existing local service, panel, and Access portal domains, and domain changes keep tunnel ingress and DNS in sync. Existing conflicting DNS records still require explicit permission to replace.
- **Readable colored logs.** Container, stack, deployment, build, backup, and update logs now show ANSI colors and emphasis instead of escape-code garbage, with readable colors in both themes. Cursor commands and other terminal controls are hidden; raw log downloads are unchanged.

## [0.11.0] - 2026-11-22

### Added
- **Release-backed plugins.** Install Dockside as a managed compose stack, check GitHub Releases for digest-pinned updates, review release notes, and protect updates with volume backups and automatic rollback. Multi-line plugin configuration is stored as base64; secrets remain encrypted.
- **Plugins dashboard.** Find Plugins after Templates to install verified versions, copy generated secrets once, review pending release notes, and attach or replace S3 backup jobs.

### Security
- **Rate limits can no longer be dodged with a fake `X-Forwarded-For`.** The panel now reads `X-Forwarded-For` (and, in tunnel mode, `CF-Connecting-IP`) only when the connection comes from a trusted proxy: by default loopback and private networks, where Traefik and the Cloudflare connector live. Requests sent straight to port 3000 from the internet are limited by their real address. If your reverse proxy reaches the panel from a public address, list it in the new `DYMINI_PANEL_TRUSTED_PROXIES` variable (comma-separated addresses or CIDR networks).
- **Access email codes allow exactly five guesses.** Parallel verify requests can no longer each get a guess while the attempt counter only goes up once, and a correct code can be used only once.
- **Checkout copies no longer follow symlinks on the server.** When a Git stack is copied to a remote server, files are written and stale files removed without following symlinks already in the checkout folder, so a link planted there (for example by a container that bind-mounts the checkout) can no longer redirect writes or deletes outside it. A deploy that would write through such a link now fails with an error naming the path.
- **Git stacks stay inside their repository.** A compose file, or a folder on its path, that is a symlink leading outside the cloned repository is now refused, and a deploy fails if the repository commits `dymini-panel-compose.yml` or `.env` as a symlink beside the compose file, so a repository can no longer make the panel read or overwrite files elsewhere on the panel host.
- **The HTTP cache no longer stores pages for signed-in visitors.** Requests that carry a cookie now skip the cache unless the rule sets the new `cache_cookies` action field, which closes a way to read another visitor's page through a crafted link such as `/account;x.css`. Extension rules no longer match paths containing `;`, and a response is only stored for a path like `.css` or `.png` when its Content-Type matches. Existing extension rules and the Static assets, WordPress, Ghost, and Next.js build asset presets keep caching for visitors with cookies; **custom page rules that relied on `bypass_cookies` must now set `cache_cookies: true`** to keep caching those visitors. The API micro-cache preset now skips any request with a cookie.
- **Google sign-in for Dymini Panel Access is tied to the browser that started it.** Starting Google sign-in now sets a short-lived cookie, and the callback refuses a sign-in link opened in any other browser, so nobody can send you a link that signs you in as them.
- **Creating the first admin account needs a setup token.** On a new install the panel writes a one-time token to `setup-token` in its data directory (`/var/lib/dymini-panel/setup-token`), and `install.sh` prints a setup link that includes it, so someone who reaches the panel before you can no longer make themselves the owner. The setup page has a new **Setup token** field; set `DYMINI_PANEL_SETUP_TOKEN` to choose the token yourself. The database now also refuses a second owner, so parallel setup requests create only one. The file is deleted once setup is done.
- **Agent enrollment requires https:// and checks the panel's CA.** `dymini-panel-agent enroll` and `install-agent.sh` now refuse an `http://` panel URL unless it points at localhost, so nobody on the network can hand a new server a fake certificate authority and take it over. The join command shown in **Servers** now includes `--ca-sha256`, and enrollment stops if the CA the panel returns does not match. **If your panel is reached over plain `http://`, put it behind HTTPS (or set `DYMINI_PANEL_PUBLIC_URL` to its `https://` address) before adding servers.**
- **Fake credentials no longer bypass the anonymous request limit.** Only requests whose session or token the panel has verified recently skip the 64 anonymous slots; a made-up `Authorization` header or session cookie now waits for a slot and gets `503` when they are busy.
- **Access sign-in links work only once, even under parallel requests.** Two simultaneous requests with the same Dymini Panel Access handoff code could both get an app session; the code is now redeemed atomically, so only the first request signs in.

## [0.10.5] - 2026-11-21

### Fixed
- **AI agent sign-in accepts longer OAuth state.** Agents such as Devin can complete approval with state values up to 4096 bytes; oversized values now report “state is too long” instead of claiming state is missing.

## [0.10.4] - 2026-11-21

### Fixed
- **More AI agents can register automatically.** MCP client registration accepts null optional metadata and JSON without a Content-Type header, replaces unsupported grant and response types with the supported code flow, and falls back to a client secret for unsupported authentication methods. Rejected registrations now return standard OAuth errors and log the reason for operators.

## [0.10.3] - 2026-11-21

### Fixed
- **Connect server-side AI agents to MCP.** OAuth registration now supports confidential clients such as Devin with a client secret sent through either HTTP Basic or the request body, regardless of the registered secret method, while public clients keep using PKCE without a secret. MCP discovery also supports path-specific well-known URLs.

## [0.10.2] - 2026-11-15

### Fixed
- **Log masking no longer hides ordinary words.** Secrets are now masked only where they stand as a whole token, so a value like `auto` no longer turns `automatic` into `***matic`, and booleans, `null` and short numbers are never masked, so `{"ok":true}` stays readable.

### Changed
- **Which environment values are masked in logs.** Container logs, stack deploy output and the central log store now mask a service's environment values only when the key names a credential (`*_PASSWORD`, `*_TOKEN`, `*_SECRET`, `*_KEY`, `DATABASE_URL`, …) or the value looks generated (long and mixing letters, digits and symbols); passwords inside connection URLs are masked too. Plain settings like `NODE_ENV=production` or `LOG_LEVEL=info` now show as written. If you keep a short, simple secret under a neutral key name, rename the key (for example `ADMIN_PASSWORD`) so it stays masked.

## [0.10.1] - 2026-11-15

### Changed
- **Container logs work for Compose stacks and need only the `logs` scope.** `GET /api/v1/services/{id}/logs` (MCP tool `get_v1_services__id__logs`) now returns the logs of every compose service under `==> name <==` headers instead of failing with `not_deployed`, and moved from the `databases` scope to `logs`: an MCP grant that read container logs through `databases:read` now needs `logs:read`.
- **Compose stack logs without picking a service.** `GET /api/v1/services/{id}/stack/logs` makes `service` optional (omit it to get every service combined) and always returns the stack's service names in `services`.

## [0.10.0] - 2026-11-14

### Added
- **Automatic `DYMINI_PANEL_IMAGE_TAG` and `DYMINI_PANEL_IMAGE_REF` injection for Compose stacks.** Reference `image: dymini-panel-image/<service>:${DYMINI_PANEL_IMAGE_TAG}` (or `${DYMINI_PANEL_IMAGE_REF}`, plus per-image `${DYMINI_PANEL_IMAGE_TAG_<SLUG>}`) in your Compose file once; every Dymini Panel Image deploy automatically writes the active tag into the stack's `.env` file, records the deployed image on the stack and deployment history, and protects the active image from R2 retention pruning without manual YAML or environment edits.
- **Overlapping Compose deployments are queued and coalesced instead of failing.** Triggering a deploy (including `dymini-panel push --deploy` or `auto_deploy`) while a stack action is already running now queues the newest deploy to run immediately after the current action finishes, superseding any older queued deploy instead of rejecting the request with `409 deploy_in_progress`.
- **Dymini Panel Image panel management and statistics for Compose stacks.** Compose stack pages now include the **Dymini Panel Image** card on the **General** tab to configure `auto_deploy`, R2 retention, and version deploys, and Compose stacks appear in `dymini-panel status` and **S3 → Dymini Panel Image**.

### Fixed
- **`dymini-panel deploy <compose> [--image <tag>]` and `dymini-panel push --deploy` now support Compose Dymini Panel Images and wait for asynchronous deployments.** Removed the `--image does not apply to compose stacks` restriction when deploying R2 images on Compose stacks, and fixed `dymini-panel push --deploy`, `dymini-panel deploy`, and `dymini-panel images rollback` to stream logs and wait until `running` or `queued` deployments complete (or return early with `--no-wait`) instead of failing immediately with `deployment <id> running`.

## [0.9.1] - 2026-11-07

### Fixed
- **`dymini-panel push` now works for Compose services.** It failed with `400: Dymini Panel Image push is only available for application services`. The image is stored as before, and a deploy loads it onto the stack's server and runs `docker compose up -d`, so reference the image (for example `dymini-panel-image/<service>:<tag>`) in your compose file.

## [0.9.0] - 2026-11-07

### Added
- **`dymini-panel skills install` teaches AI coding agents about Dymini Panel.** It installs a skill for Claude Code, Codex, Cursor, or any agent that reads skill folders (`--agent`, `--project`, `--dir`) that explains what Dymini Panel is, how to use the CLI and MCP tools, and when to ask you first. `dymini-panel skills list`, `remove`, and `print` manage it; files `dymini-panel` did not write are never overwritten without `--force`.
- **Search the Dymini Panel documentation from the panel you host.** The panel now serves its own guides, so an agent or you can read the docs of the exact version you run. AI agents get three new MCP tools (`get_v1_docs_search`, `get_v1_docs__name_`, `get_v1_docs`, under the `system:read` permission), and the CLI gets `dymini-panel docs search`, `read`, and `list`.
- **Delete a project, an environment, or a service from the panel.** **Projects** now has **Delete project** and **Delete environment**, and the service page has **Delete service**. Each asks you to type the name first, and deleting is also available through the API and MCP (`DELETE /api/v1/projects/{id}`, `/environments/{id}`, `/services/{id}`).

### Fixed
- **Deleting a project or an environment now removes the containers of its services.** Before, the database rows were deleted but the containers (and compose stacks) kept running on the servers; they are now stopped and removed, and the routes are republished. Deleting an environment is recorded in the audit log as `environment.delete`.

## [0.8.1] - 2026-11-07

### Added
- **BuildKit, automatic `GIT_SHA` and `BUILD_TIME` build args, `--platform`, `--no-cache`, `--progress`, and build context warnings in `dymini-panel build`.** `dymini-panel build` now enables BuildKit (`DOCKER_BUILDKIT=1`), automatically passes `GIT_SHA` and `BUILD_TIME` as `--build-arg`s (plus custom `build_args` from `dymini-panel.toml` or `--build-arg KEY=VAL`), supports `--platform`, `--no-cache`, and `--progress`, reports the build context size sent to Docker (warning when it exceeds 200 MiB), falls back cleanly with a notice outside a Git repository, and prints a complete build summary.
- **Upload progress, automatic retries, duplicate-upload skipping, and Cloudflare Access Service Token support in `dymini-panel push`.** `dymini-panel push` now skips uploading when the exact tag and SHA-256 digest are already present in Cloudflare R2, reports upload progress with automatic retry on transient network or `502`/`503`/`504` errors, prints a full summary with next steps, and supports `CF_ACCESS_CLIENT_ID` and `CF_ACCESS_CLIENT_SECRET` when the panel is behind Cloudflare Access.

### Fixed
- **Active deployments are never pruned or deleted from local storage or Cloudflare R2.** `local_keep_count` and `r2_keep_count` retention pruning now protect the image currently deployed on the service in addition to the newest build, and `dymini-panel images remove` refuses to delete an image version that is currently deployed.
- **`dymini-panel login`, `dymini-panel push`, and all CLI commands work when the panel is behind Cloudflare Access.** When **Let AI agents and API clients through** is enabled under **Security → Cloudflare**, the CLI (`--browser`, `--device`, and API token modes, plus `dymini-panel push` and `dymini-panel deploy`) now automatically routes API requests through the bypassed `/mcp/api/v1` path, and the panel's Cloudflare Access guard accepts CLI handshake and `Bearer rdr_...` requests while still blocking browser cookie requests that lack a valid Cloudflare Access token.
- **Subcommand `--help` flags in the `dymini-panel` CLI.** `dymini-panel build --help`, `dymini-panel push --help`, `dymini-panel login --help`, and all other subcommands now print usage instead of failing with `unknown option --help`.

## [0.8.0] - 2026-11-06

### Added
- **A Dymini Panel Image page to manage images on your servers.** **S3 → Dymini Panel Image** shows whether the bucket, retention, CLI client, and first push are set up, checks the bucket with a live write/read/delete test, charts pushes, builds, and image deploys over 30 days, lists usage per service and the latest pushes, and shows every `dymini-panel login` client. You can deploy, free bucket space for, or delete any version, and set the bucket and retention (by count and by days) from the same page.
- **Dymini Panel Image status on the Overview page.** A small card shows the bucket, signed-in clients, versions on R2, recent pushes, and how many setup steps are left.
- **Dymini Panel Image overview in the API and for AI agents.** `GET /api/v1/image-store/overview` returns setup status, push and build counts for the last 30 days, per-service usage on the bucket, recent pushes, and the command-line clients that signed in; `POST /api/v1/image-store/test` checks the bucket by writing, reading, and deleting a probe object. Both are available as MCP tools in the `source` scope.
- **`dymini-panel status`, `dymini-panel whoami`, and `dymini-panel images remove`.** `dymini-panel status` shows the Dymini Panel Image setup checklist, push and build counts, and usage per service (`--check` also tests the bucket); `dymini-panel whoami` shows the panel and account in use; `dymini-panel images remove <tag>` deletes a version from the bucket and the history, or only frees its bucket space with `--r2-only`.

### Fixed
- **`dymini-panel login --browser` and `--device` work when you are not signed in to the panel yet.** The panel used to drop the authorization page when it sent you to the sign-in form, so the request was never approved; after signing in you now land back on it.

### Changed
- **The menu is regrouped.** **S3** now holds S3 destinations, Dymini Panel Image, and Backups; **Observe** has Monitoring, Load, Logs, and Alerts; **Network & security** has Security, Certificates, and Cache; **Integrations** has Git providers and Registries. The Dymini Panel Image store settings moved from S3 destinations to the new Dymini Panel Image page (**Setup** tab).

## [0.7.0] - 2026-11-05

### Added
- **Local CI/CD build, R2 push, dual retention, and native self-update in the `dymini-panel` CLI.** Run `dymini-panel init` to create a `dymini-panel.toml` project file, `dymini-panel build` to run your local CI checks and build a compressed Docker image locally, `dymini-panel push` to upload it to Cloudflare R2, `dymini-panel deploy` (or `dymini-panel deploy --build`) to deploy or re-upload local versions, `dymini-panel images` (`list`, `prune`, `rollback`) to manage versions across your machine and R2, and `dymini-panel update` to update the native CLI binary on macOS, Windows, and Linux.
- **Dymini Panel Image store on Cloudflare R2 with automatic retention pruning and deploy policies.** Connect a Cloudflare R2 or S3 destination in **Backups → S3 destinations** as the Dymini Panel Image store, choose per-service whether a pushed image deploys immediately or only sends a notification, and set how many image versions stay on R2 to save storage cost while older versions remain on the developer's machine for rollback or re-upload.
- **Three ways to sign in from the `dymini-panel` CLI, with revocation on the panel.** Sign in with an API key, authorize in your browser (`dymini-panel login --browser`), or enter an 8-character device code (`dymini-panel login --device`) on **Account → API tokens**. Each token shows how it signed in and can be revoked at any time.

## [0.6.1] - 2026-11-04

### Fixed
- **SSH through Cloudflare works on an account with no SSH certificate authority yet.** Setting it up failed with "gateway_ca_not_found (code 12112)"; Dymini Panel now creates the authority when Cloudflare says there is none.

## [0.6.0] - 2026-11-03

### Added
- **Cloudflare Zero Trust, as an optional mode.** **Security → Cloudflare** can create a Cloudflare Tunnel with one to five replicas, publish the panel and every app domain through it (DNS records included), and put the panel behind Cloudflare Access with an email allow list. Nothing changes until you set it up, and every step can be undone. Full guide: `docs/cloudflare.md`.
- **SSH through Cloudflare.** Optional short-lived SSH certificates through Cloudflare Access for Infrastructure, so no SSH keys are kept on the server. The panel shows a script to run as root that makes `sshd` trust Cloudflare; it never edits `sshd_config` itself.
- **Close the public ports from the installer.** `install.sh --close-ports` stops Traefik from listening on 80 and 443 and keeps the panel on `127.0.0.1:3000`, once a tunnel replica is running; the choice survives upgrades. `install.sh --open-ports` undoes it. The panel shows a preflight checklist before you do.
- **AI agents can manage it.** A new `cloudflare` permission scope covers the same operations through the API and MCP. Full control can change them; the Operate template can only read.

### Changed
- **Behind a tunnel, Dymini Panel reads the visitor address from Cloudflare.** Rate limits, Dymini Panel Access, and the audit log use the real visitor instead of Cloudflare's address. This only applies when the tunnel is on and the request comes from a private address.
- **Domains published through the tunnel use Cloudflare's certificate.** Traefik serves them on HTTPS without Let's Encrypt and without an HTTP redirect, because port 80 can be closed.

### Fixed
- **Re-running the installer protects the database and Traefik.** Containers created before they were protected kept a normal OOM score, so the panel showed "partly protected" and the kernel could stop them first. `install.sh` now recreates them (their data is kept). It also checks for the container itself, not a volume of the same name, so a missing database or Traefik container is created again.
- **Re-running the installer no longer starts an old panel.** `install.sh` now pulls the newest `latest` panel image every time. Before, a copy pulled earlier was reused, and a panel updated since then stopped with "migration was previously applied but is missing".

## [0.5.1] - 2026-10-24

### Fixed
- **Release 0.5.0 is superseded.** 0.5.1 has the same changes as 0.5.0 and fixes a flaky test that failed the 0.5.0 build; update to it directly.

## [0.5.0] - 2026-10-24

### Added
- **Dymini Panel Access for internal apps.** Add people by email, group them into departments and ranks, and require sign-in before an app receives a request. Sign-in is Google or a 6-digit email code, and both require Cloudflare Turnstile. The portal is at `/access`, or on a hostname you choose. An app can ask Dymini Panel who the current session belongs to. Other Access administrators cannot remove the original Access administrator.
- **Email for Access codes.** Send codes with Resend, SMTP, or Cloudflare Email Sending. Send a test message from **Dymini Panel Access**.
- **A security page.** **Security** shows certificate expiry and SSL events, checks deployed domains for common exposed files and for plain HTTP or raw-IP access, and applies shared rate limits with counts of allowed and blocked requests.
- **Recovery codes for the panel authenticator.** After you turn on the authenticator, Dymini Panel shows eight single-use codes. Each one signs you in once if you lose the authenticator.

### Changed
- **Apps no longer publish the same host port by default.** Network isolation is on. Two apps can both listen on port 80; each has its own address on the internal network, and a domain routes to the right one. Turn it off on that app only when it must bind a host port. The next deploy applies the change.
- **You can edit a domain after adding it.** Change the hostname, port, SSL mode, or stack service. Routing updates immediately.
- **Extra panel administrators cannot remove the owner.** The first Dymini Panel account stays an administrator. Other administrators can manage the panel, but they cannot delete that account or change its role.

## [0.4.1] - 2026-10-24

### Added
- **Check the panel's SSL certificate.** **Certificates → Panel domain** has a **Check SSL** button. It connects to the saved panel domain over HTTPS, as a browser would, and shows whether the certificate is trusted, whether it covers the domain, who issued it, and how many days are left. AI agents can run the same check.

### Changed
- **The panel domain is also the AI agent sign-in address.** The domain you save under **Certificates → Panel domain** is what Dymini Panel gives to AI agents such as Claude, so you no longer need to set `DYMINI_PANEL_PUBLIC_URL` to match it.

### Fixed
- **AI agents can connect again behind an HTTPS panel domain.** If Dymini Panel was installed by IP address and the panel later moved to an HTTPS domain, agents such as Claude were told to sign in at the old `http://` address and failed with "Couldn't register". Dymini Panel now advertises the panel domain, or the HTTPS address the agent actually used.

## [0.4.0] - 2026-10-24

### Added
- **Cache effectiveness and a memory ceiling.** **Operate → Cache** shows the hit ratio and memory use over the last 14 days, and lets you limit the cache to a share of the machine (15% by default). Unless you set a higher ceiling, the cache stays at or below 384 MiB. A response larger than that budget is not stored.
- **AI agents can control Dymini Panel.** Add the panel address ending in `/mcp` to an agent. You sign in, pick **Full control** (read and change every setting and all data), **Read everything**, **Operate**, **Watch**, or a custom set of permissions. The agent gets a short-lived access token that refreshes on its own for 90 days. Using a refresh token twice revokes that approval. Revoke an agent from **Admin → AI agents**.
- **Git stacks run on extra servers.** A stack whose compose file is in Git can deploy on a server that runs the agent. Dymini Panel copies the repository's files to that server and leaves files you created there, such as a database directory mounted into the stack, in place. The agent has to be connected. A repository larger than 512 MiB is refused.
- **Cached pages can be kept on disk.** A cache policy has a disk budget. Leave it blank and caching stays in memory, as before. Set it and responses are kept on disk across a cache restart, while the busiest ones stay in memory. The Cache page shows how much disk is in use.
- **A pull request can get its own preview.** Turn on **Preview pull requests** on a service's Git source. Opening, updating, or reopening a pull request against that branch creates a copy of the service with a preview address; closing the pull request removes it. Pull requests from another repository are ignored. A GitHub App connected before this release needs the **Pull request** event turned on in the app's settings on GitHub, or previews will not start.

### Changed
- **Update checks and the install scripts use `dymini/panel`.** This update switches a panel that still has the old default. Rename the GitHub repository to that name before you check for updates or install from the release URL. If you have not renamed it yet, set the repository back to the previous name under **System → Updates** or with `DYMINI_PANEL_GITHUB_REPO`.
- **The cache container is limited to 512 MiB.** New installs, and the next run of `install.sh` on an existing machine, stop `dymini-panel-cache` at `DYMINI_PANEL_CACHE_MEMORY` (default `512m`) before it can fill the host. If you raise the ceiling in the panel above that, raise `DYMINI_PANEL_CACHE_MEMORY` and run the installer again.

### Fixed
- **A cancelled stack is free as soon as its deployment ends.** Cancelling, failing, or finishing a stack action updates the stack and the deployment together, so the stack does not stay on Deploying after the deployment is already over and the next action is accepted.
- **A panel backup restores on PostgreSQL 16.** PostgreSQL 17's restore tool sends `transaction_timeout`, which PostgreSQL 16 rejects. Restoring onto 16 now skips that setting instead of stopping.

### Security
- **The panel sends stricter browser headers, and the cache admin port slows repeated purge and reload calls.** Pages cannot be framed by another site, and a stolen cache admin token cannot flush the cache hundreds of times a second.

## [0.3.1] - 2026-10-16

### Fixed
- **Agent updates reliably start the downloaded binary.** The agent waits until the staged file is fully closed before checking its version, avoiding intermittent Linux "Text file busy" errors.
- **Complete installation and update downloads.** This release includes the installers, signed checksums, binaries and container images missing from the incomplete 0.3.0 release. It also includes the changes listed below; no manual migration is required.

### Added
- **The panel stays reachable when the server is overloaded.** A load guard reads the panel server's memory and CPU every few seconds. While the server is busy, new builds (and push deploys of stacks that build) wait in the queue; when free memory is about to run out, running builds are stopped and the reason is written to their log, so the panel, its database and Traefik keep enough room to answer. The guard is on by default and its thresholds can be changed (`busy` below 15% free memory or above 90% CPU, builds stopped below half the memory reserve). A build held only because of CPU starts anyway after 20 minutes.
- **Load page.** **Operate → Load** shows the panel server's memory, CPU, swap, load and memory pressure with the guard's thresholds drawn on the bars, why builds wait, the build queue, how the panel, its database and Traefik are protected, the guard settings, and what to do if the panel stops answering. A banner on every page says when the server is out of memory, builds are paused, or builds wait for room.
- **Search and jump from anywhere.** Press **Ctrl K** (**⌘K** on a Mac) or **/**, or use the search box in the header, to open any page or service by typing part of its name (Vietnamese works without accents) and to run common actions.
- **Connection status in the header.** A dot shows whether the panel answers normally, slowly, is busy, or is not reachable; pages retry with growing pauses instead of failing at once.
- **Pause, cancel and limit builds.** Admins can pause every new build, cancel all queued and running builds at once, and set how many builds run at the same time on one server (the API is under `/api/v1/load`).

### Changed
- **Redesigned overview.** The overview opens with a health summary that lists each problem with the button that fixes it, shows builds running and waiting next to servers, services and alerts, adds the services using the most CPU or memory with a Stop button, and shows the panel server's load and build controls beside the service list.
- **Apps are killed before the panel when memory runs out.** App, database and stack containers now start with a higher OOM score, and the panel, its database and Traefik get more CPU weight than apps (applied on every panel start). Redeploy an app to give its container the new score. New installs start the panel, Postgres and Traefik with a low OOM score; on an existing install the panel gets it with the next panel update, and Postgres and Traefik when their containers are recreated by `install.sh`.
- **A flood of anonymous requests no longer locks you out.** Requests from signed-in people and API tokens always get through; anonymous requests (webhooks, sign-in pages, scanners) are answered "busy, try again in a few seconds" when 64 are already in progress.
- **The agent on extra servers is protected the same way.** New agent installs run the agent and Traefik with a low OOM score and a higher CPU weight, so the panel can still stop apps on an overloaded server. For an agent installed earlier, add `OOMScoreAdjust=-900` and `CPUWeight=1000` with `systemctl edit dymini-panel-agent`, then restart it.

### Fixed
- **Readable errors when a proxy answers instead of the panel.** When Traefik answers "Bad Gateway" because the panel is restarting or overloaded, pages show that error and keep retrying, instead of a JSON parse error.

## [0.2.0] - 2026-10-12

### Added
- **Watch a stack deploy while it happens.** The Deployments tab shows the output of `docker compose` (image pulls, build steps, container start-up) as it is produced, opens the running deployment's log by itself, follows the newest line, and shows the current step on the row. Before, the log appeared only when the action had finished, so a long build looked frozen.
- **Cancel a running stack action.** A Cancel button stops a deploy, build or pull that is taking too long or went wrong; the deployment ends as *cancelled* and the stack accepts new actions again.
- **Time limit for stack actions.** An action that runs longer than `DYMINI_PANEL_STACK_TIMEOUT_SECS` (default one hour, `0` for none) is stopped and recorded as failed, instead of blocking the stack forever.
- **Rebuild and deploy, Pull and deploy.** Two new actions: rebuild stacks that build from source (`up --build`), or fetch newer versions of every image first (`up --pull always`). *Build images on every deploy* makes the normal Deploy rebuild too. A plain Deploy still reuses images built earlier; the stack page now says which services build from source.
- **Deploy a Git stack when you push.** *Deploy when I push to the branch* (stack source settings) lets the GitHub App webhook deploy the stack on every push to its branch.
- **Saved registry logins work for stacks.** Logins from the Registries page, such as GitHub's `ghcr.io`, are now used when a stack pulls its images, so private images no longer need `docker login` on the server by hand. A refused pull tells you which registries the stack uses. The Registries page now says so.
- **Connect GitHub with one button.** Git providers has a "Connect with GitHub" card that creates and installs a private GitHub App for you; there is no app id, installation id or private key to copy any more. Pushes to the repositories you pick build the matching services when the panel can be reached from the internet.
- **Import many environment variables at once.** *Import .env* on the Environment tab takes a pasted `.env` block or a file, previews every key as new, changed or unchanged, and saves them all in one step; if any line is wrong nothing is saved.
- **See that a variable was saved correctly.** The Environment list shows when each key was last changed and how many characters its value has, and *Check value* tells you whether a value you type matches the saved one. The saved value is still never shown.
- **Warning when the panel is opened over plain HTTP.** A banner stays on every page (and on the sign-in screen) while the address is `http://` and not this computer, saying that passwords and secrets can be read on the network, with a link to the Certificates page where the panel can get its own domain and certificate. Saving an environment variable, registry, S3 or Git credential over HTTP now asks you to confirm first (once per browser tab).
- **See what a Git stack needs before its first deploy.** *Refresh from Git* reads the compose file from the repository without deploying, so the stack page shows its services, the generated file and any warnings, and the Environment tab lists the variables the file reads that still have no value (picking one fills in its key). Before, you found out only after a failed deploy.
- **Pick the repository, branch and compose file from GitHub.** With a GitHub App provider the Source forms show the repositories the app can read, the branches of the one you chose (default first), and the compose files found on that branch, instead of free text. Saving a source now asks GitHub whether the app can read the repository and the branch, so a typo or a repository outside the installation is refused immediately rather than at the first deploy.
- **Choose a stack's compose project name.** When creating a stack, or on its source form until the first deploy, you can set the compose project name. Using the name of a project already running on the server lets the stack take over its containers and named volumes (databases keep their data) instead of getting a new random name. The guide now also explains how to dump and restore a database or copy a volume.
- **Release notes for everything an update brings in.** System → Updates now lists the notes of every release between the installed version and the newest one, and shows them before you press Update.

### Changed
- **Variables with a fallback are no longer reported as missing.** A stack that reads `${NAME:-default}` only lists `NAME` under *Not set* when the file has no fallback.
- **Long deployment logs are cut in the list.** Each deployment keeps the last 1 MiB of output; the Deployments tab shows the last 200 000 characters with a link to the whole log.

## [0.1.5] - 2026-10-12

### Changed
- **Projects page redesigned** as a workspace: projects on the left, the selected project's environments and services on the right, with search and a phone layout.
- **Service page redesigned** with clearer tabs and details.
