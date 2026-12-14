# Databases

Dymini Panel runs one-click Postgres, MySQL, MariaDB, MongoDB and Redis services. Each
database service has a **Database** section in the web dashboard and a database screen
in the [iOS app](ios-app.md), and AI agents control the same features over
[MCP](mcp.md). Postgres, MySQL, MariaDB and Redis are supported by the console.
MongoDB has health metrics and a web terminal for document queries and changes.

Everything runs through the database's own client (`psql`, `mysql`/`mariadb`,
`mongosh`, `redis-cli`) inside its container, so it works on remote servers too and no database
port has to be published. The panel passes stored passwords directly to clients
and keeps them out of console requests, responses, logs and the audit log.

A fresh database runs on a single server. When you run a multi-primary cluster
(see [Dual-primary active-active cluster](primary-cluster.md)), eligible
PostgreSQL, MySQL, MariaDB, and Redis databases are automatically converted to
**Parallel database HA** as soon as a second primary node comes online, running
streaming standby replicas (`<container>-replica`) on peer primary nodes with
one-click promotion under **General → Parallel database HA** (and on the API/MCP
at `/api/v1/services/{id}/database-ha`).

## Find databases across projects

Open **Projects → Databases** or follow **Database statistics** from **Observe
→ Statistics**. Search by database component, project, environment, stack or
server, and filter by engine. Each row links to its database console and shows
the latest sampled connections, throughput, SQL storage or Redis memory, and
cache hit ratio when available. The table uses samples from the last two
minutes and leaves unavailable metrics blank.

Agents can read the same inventory with `GET /api/v1/databases` or the
`get_v1_databases` MCP tool using `databases:read`. The inventory returns
service and monitoring metadata without login credentials.

## Databases inside Compose stacks

Open a stack's **General → Services** and choose **Connect database** beside
the service. The engine is suggested when the image is recognized. For a
custom image, select the engine in the connection form. **Use credentials from
the running container** detects the resolved environment, including values
provided through Compose interpolation or an environment file. For PostgreSQL,
it reads `POSTGRES_USER`, `POSTGRES_DB` and `POSTGRES_PASSWORD` (or `PGPASSWORD`).
For MySQL and MariaDB it reads the standard `MYSQL_*` or `MARIADB_*` variables.
Use `root` explicitly to select the root password when the container also defines
an application login. For MongoDB it reads `MONGO_INITDB_ROOT_USERNAME`,
`MONGO_INITDB_ROOT_PASSWORD` and `MONGO_INITDB_DATABASE`, with `admin` as the
authentication database.
For Redis, it reads `REDIS_USERNAME` and `REDIS_PASSWORD` (or `REDISCLI_AUTH`).
It can also use a resolved `--requirepass` argument passed directly to `redis-server`.
Enter a database, username, or internal port to override the defaults. The
panel checks the login over loopback before saving it. It encrypts the password
on the server. To pick up a rotated password, edit the connection and select
the container credentials again.

For a dedicated login, a Docker secret file, or a Redis password supplied through
a server config or custom startup script, clear the checkbox and enter the
login manually. Redis uses the default user unless you enter an ACL username.
You can leave the password empty for a passwordless server.

The client must be installed in the database container. It connects over TCP
to loopback, so there is no need to publish a host port. The console supports
one running container per Compose service. Use a dedicated read-only login
with the permissions needed to browse data and inspect server statistics.
The panel encrypts the connection password. Editing the connection with the
password field empty keeps the saved password. Use **Clear saved password**
when switching to passwordless authentication.

A connected database has its own health history, data browser, read-only
console, insights, sessions and agent settings. Agent data access starts at
**Off**. Administrators can enable **Read** in the web dashboard. The Compose
stack still deploys and stops the service. Database writes, session
cancellation, and managed database backup and restore are available on
standalone database services.

A connection follows the Compose service key when the container is replaced.
Use **Edit connection** to update the default database, username, or port.
The connection ID, agent access, query limits, and chart history are kept.
Changing the engine requires a disconnect. Disconnecting leaves the running
stack and its data in place. Reconnecting creates a new ID and starts a new
chart history.

For API or MCP access, list services and their connected database IDs with
`GET /api/v1/services/{stack_id}/stack/components`. Administrators can connect
or disconnect with `PUT` or `DELETE /api/v1/services/{stack_id}/stack/databases/{component}`.
Set `use_runtime_credentials: true` and omit `password` on PUT to detect and test
the login. An AI agent can use this mode while the connection's agent data
access is off. A person can enable read access after reviewing the connection.
Pass the returned database ID to `/api/v1/services/{id}/db` and use it as
`service_id` when reading database charts from `GET /api/v1/metrics`. The
inventory and connection operations use the `databases` scopes.

## Extract a Compose database into its own service

Connect the running PostgreSQL, MySQL, MariaDB, MongoDB, or Redis component, open its database page,
and choose **Extract as a service**. Review the container, storage and networks
in the preview, then enter a service name in the same environment. The panel
transfers the existing container to the new service without restarting it.
Applications keep their existing Compose hostname, port, and credentials
through the same Docker networks. The console ID, charts, encrypted password,
agent access and query limits carry over.

The new database has its own lifecycle actions, logs, console, and backups.
It retains its existing image, startup configuration and storage. For
PostgreSQL, MySQL, MariaDB, and Redis databases hosted on a primary cluster
node, the extraction preview reports **Parallel HA** readiness and lets you
enable parallel standby replication right after conversion (or pass
`"enable_ha": true` on `POST .../extraction`); the existing container is
attached to `dymini-panel-proxy` without restarting so peer primary nodes can
replicate from it while Compose apps keep their existing network and hostname.
Make sure Redis has snapshots or append-only persistence enabled before extracting it.
The preview requires a writable data mount and a saved login that can inspect
the database's storage settings. Update the agent before extracting on a remote
server. A component with a panel domain or with another component sharing its
network, IPC, or process namespace needs those dependencies removed first.

For inline stacks, the panel removes the component from the stored Compose
source. For Git stacks, the generated Compose file excludes the component on
each deploy. The panel removes `depends_on` references to it and treats the
retained networks and volumes as external. Application startup now depends
on the independently managed database being available. Use the panel's stack
actions for the source project. A manual `docker compose up --remove-orphans`
against that project could delete the transferred container, which retains its
original Docker labels. An inline or Git stack must keep at least one other
component.

### MCP workflow

1. Call `get_v1_services__id__stack_components` with the source stack ID.
   If needed, use `put_v1_services__id__stack_databases__component` with
   `use_runtime_credentials: true` to connect the running instance.
2. Call `get_v1_services__id__stack_databases__component__extraction` and review
   the container ID, image, storage, and networks with the operator.
3. Call `post_v1_services__id__stack_databases__component__extraction` with the same
   path and this body.

   ```json
   {"name":"production-postgres","expected_container_id":"<ID from the preview>"}
   ```

4. Open the returned service by ID and check `get_v1_services__id__db_overview`.
   For an application smoke test, verify it still reaches the original database
   hostname. Subsequent lifecycle actions use the standalone service ID.

The preview has no side effects. A stale container ID requires a fresh preview.
Repeating a completed extraction with the same name returns the existing
service. The preview requires `databases:read` and the transfer requires
`databases:write`, both with an administrator grant.

## Switch PostgreSQL databases

Use the **Database** dropdown in **Health**, **Data**, **Console**, or
**Insights** to select a database on the same PostgreSQL instance. The
selection applies across these tabs. Live health numbers follow the selection.
Historical charts track the configured default and appear when viewing it.
After editing the default, the existing history still includes earlier samples.

`GET /api/v1/services/{id}/db/databases` returns `default_database` and an
alphabetized list of database names and sizes for non-template databases that
allow connections and for which the stored login has `CONNECT` permission.
The list is read-only and requires `agent_access` of at least `read` for agents.

Pass the optional `database` query parameter to `db/overview`, `db/insights`,
`db/tables`, `db/table`, `db/rows`, `db/query`, `db/explain`, or `db/execute`.
Without it, the operation uses the configured default. PostgreSQL checks the
stored login's permissions in the selected database. Console access rules
apply to every selection, including Compose's read-only policy. To limit
which databases an agent can query, use a PostgreSQL role with access only
to the intended databases.

For MCP, use `get_v1_services__id__db_databases` to discover names. For
example, call `post_v1_services__id__db_query` with these arguments.

```json
{
  "path": { "id": "<database connection ID>" },
  "query": { "database": "knotree" },
  "body": { "sql": "SELECT current_database()" }
}
```

## Health and charts

**Database → Health** shows the headline numbers (connections, cache hit ratio, size or
memory, uptime), every counter the engine reports, and charts over 15 minutes to 30
days. The panel samples each running database every 30 seconds and stores these
metrics:

| Metric | Meaning |
| --- | --- |
| `db_connections`, `db_active_connections` | Open and busy connections |
| `db_ops_per_sec` | Transactions (Postgres), queries (MySQL/MariaDB), operations (MongoDB), or commands (Redis) per second |
| `db_reads_per_sec`, `db_writes_per_sec` | Rows read and rows written per second (SQL engines) |
| `db_cache_hit_ratio` | Shared buffers, buffer pool or keyspace hit ratio, 0 to 1 |
| `db_size_bytes`, `db_memory_bytes` | Database size (SQL) or memory used (Redis) |
| `db_keys`, `db_blocked_clients` | Redis keys and blocked clients |
| `db_longest_query_secs`, `db_waiting_locks` | Longest running statement and waiting locks (Postgres) |

MongoDB uses `serverStatus` for connection counts, operation counters, resident
memory and uptime. Its size is the configured database's storage plus index
size. The saved login needs permission to run those commands.

`GET /api/v1/services/{id}/db/overview` returns the current numbers and, in
`chart_metrics`, the metric names that apply to the engine. Pass them to
`GET /api/v1/metrics?service_id={id}&metrics=…&range=1h` (at most 8 per call).

## Console

**Database → Console** runs SQL or Redis commands.

- **Run read** accepts one read statement (`SELECT`, `WITH`, `SHOW`, `EXPLAIN`,
  `VALUES`, `TABLE`, `DESCRIBE`) or one read Redis command (`GET`, `HGETALL`, `SCAN`,
  `INFO`, `SLOWLOG GET`, …). SQL reads run in a read-only session, so a read can never
  change data, and stop after the row limit. Functions with side effects
  (`pg_terminate_backend`, `set_config`, …) and password hash catalogs are refused.
- **Explain** and **Explain analyze** show the query plan; analyze runs the statement
  and is only allowed for reads.
- **Apply changes** (administrators) runs one or more statements separated by `;`.
  They run in one transaction when the engine allows it, so a failing statement rolls
  everything back; the result says `transactional`. Postgres statements that cannot
  run in a transaction (`VACUUM`, `CREATE INDEX CONCURRENTLY`, `CREATE DATABASE`,
  `ALTER SYSTEM`) and scripts that contain `BEGIN`/`COMMIT` run one by one, as do
  MySQL scripts with DDL (which commits implicitly). On failure the error says which
  statement failed and whether earlier ones were applied.
- **Destructive statements** — `DROP`, `TRUNCATE`, `ALTER … DROP`, `DELETE` or `UPDATE`
  without `WHERE`, `FLUSHDB`, `FLUSHALL`, `SCRIPT FLUSH`, `FUNCTION FLUSH/DELETE` — are
  not run until you confirm them. Over the API the first call returns `409
  confirmation_required` and nothing runs; send the same request again with
  `confirm_destructive: true`.
- **Always refused**: client commands (`\d`, `\!`, `\copy`, `SOURCE`, `SYSTEM`, `PAGER`,
  `DELIMITER`, `USE`), `COPY`, `LOAD DATA`, `INTO OUTFILE`, `LOAD_FILE`, server file
  functions (`pg_read_file`, `lo_export`, …), `ALTER SYSTEM` for `*_command` and
  library settings, and Redis `MONITOR`, `SUBSCRIBE`, `KEYS`, blocking pops,
  `SELECT`, `MULTI`, `SHUTDOWN`, `DEBUG`, `REPLICAOF`, `MODULE LOAD`, `CONFIG SET dir`
  or `requirepass`, and ACL changes. Each refusal explains what to use instead
  (for example `SCAN` instead of `KEYS`, the `db` field instead of `SELECT`).

Rows per query (default 500, at most 5000) and the statement timeout (default 30
seconds, at most 300) are set per connection under **Agent access**; requests may ask for
less, never more. Every change is recorded in the audit log with literals hidden.

## Data

**Database → Data** lists tables and views with row estimates and sizes. Open a table
to see its columns, its indexes (definition, size, scans) and its rows, page by page
and sorted by any column. For Redis it is a key browser: keys are scanned with `SCAN`
in steps (so a large keyspace never blocks Redis), filtered by pattern, type and
database number, with type, TTL and memory per key; open a key to see its value
(the first 64 KiB of a string, or the first elements of a list, set, hash, sorted set
or stream).

## Insights

**Database → Insights** checks the database and lists findings, critical first, each
with a suggested statement or command. Suggestions never run by themselves: review
them and use **Open in console**.

- Postgres: tables read mostly by sequential scans, unused, duplicate and invalid
  indexes, foreign keys without an index, tables without a primary key, dead rows
  that need `VACUUM`, tables never analyzed, long-running and idle-in-transaction
  sessions, blocked sessions, low cache hit ratio, connections near the limit,
  deadlocks, temporary files, and the slowest statements when `pg_stat_statements` is
  installed.
- MySQL and MariaDB: tables without a primary key, fragmented tables, long-running
  threads, unused and redundant indexes (after one day of uptime), queries that scan
  without an index, low buffer pool hit ratio, connections near the limit, temporary
  tables on disk, slow query log and performance_schema off, and the slowest statement
  digests.
- Redis: no memory limit, memory near the limit, evictions, fragmentation and
  swapping, failed snapshots or append-only writes, rejected connections, keys without
  TTL, low hit ratio, and the slow log.

## Sessions

**Database → Sessions** lists connected clients with state, duration, current query
and blocking sessions, refreshed every 5 seconds. Administrators can cancel a
session's statement or close the session (`pg_cancel_backend`/`pg_terminate_backend`,
`KILL QUERY`/`KILL`, `CLIENT KILL`).

## Agent access

AI agents connected over MCP and the iOS app sign in with an agent grant. Besides
their approved scopes (`databases:read`, `databases:write`), each connection has an
**agent access** setting:

| Setting | Agents and the iOS app can |
| --- | --- |
| **Off** | Read health numbers only |
| **Read** (default for managed services) | List PostgreSQL databases, browse tables, rows and keys, run read queries and plans, read insights and sessions |
| **Read and write** | Also apply changes, run Redis writes, and cancel or close sessions |

Destructive statements still need `confirm_destructive` at every level. People signed
in to the panel follow their role instead (writes need an administrator). An agent can
lower the setting but never raise it; raise it from the web dashboard. Changes are
audited.

## API

All endpoints live under `/api/v1/services/{id}/db` and have the `databases` tag:

| Endpoint | Scope | Purpose |
| --- | --- | --- |
| `GET settings`, `PUT settings` | read / write | Agent access, rows per query, timeout |
| `GET overview` | read | Numbers and chart metric names |
| `GET databases` | read | PostgreSQL database names, sizes, and the configured default |
| `GET insights` | read | Findings and slowest statements |
| `GET tables`, `GET table?name=&schema=` | read | Schema |
| `GET rows?name=&schema=&limit=&offset=&order_by=&order=` | read | Rows |
| `POST query`, `POST explain` | read | One read-only statement, or its plan |
| `POST execute` | write | Changes |
| `POST redis/query`, `POST redis/execute` | read / write | Redis commands (`args` or `command`, `db`) |
| `GET keys?pattern=&cursor=&count=&type=&db=`, `GET key?key=&db=&limit=` | read | Redis keys |
| `GET activity`, `POST activity/{session}/cancel` | read / write | Sessions |

`POST query`, `POST explain` and `POST redis/query` only read, so they need
`databases:read` even though they are POST requests.
