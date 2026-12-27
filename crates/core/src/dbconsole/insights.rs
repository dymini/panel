//! Health checks, statistics and advice for managed databases.
//!
//! The server runs the read-only queries below and hands the results to the
//! functions here, which turn them into numbers for charts and findings with
//! a suggested fix. Suggestions are text: nothing here runs them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::output::QueryResult;
use super::sql::{quote_ident, SqlDialect};

/// One number on the overview.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DbStat {
    /// Stable machine name, e.g. `cache_hit_ratio`.
    pub key: String,
    pub label: String,
    pub value: f64,
    /// `count`, `bytes`, `percent`, `seconds`, `ms`, or `ratio`.
    pub unit: String,
}

/// Something worth looking at, with how to fix it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DbFinding {
    /// `critical`, `warning`, or `info`.
    pub severity: String,
    /// `performance`, `indexes`, `maintenance`, `capacity`, `reliability`, or `schema`.
    pub category: String,
    /// Stable machine name of the check, e.g. `unused_index`.
    pub check: String,
    pub title: String,
    pub detail: String,
    /// Table, index, session or setting the finding is about.
    pub object: Option<String>,
    /// SQL or Redis command that addresses it. Review before running it with
    /// the execute endpoint.
    pub suggestion: Option<String>,
}

impl DbFinding {
    fn new(severity: &str, category: &str, check: &str, title: String, detail: String) -> Self {
        Self {
            severity: severity.into(),
            category: category.into(),
            check: check.into(),
            title,
            detail,
            object: None,
            suggestion: None,
        }
    }

    fn object(mut self, object: impl Into<String>) -> Self {
        self.object = Some(object.into());
        self
    }

    fn suggest(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }
}

fn stat(key: &str, label: &str, value: f64, unit: &str) -> DbStat {
    DbStat {
        key: key.into(),
        label: label.into(),
        value,
        unit: unit.into(),
    }
}

fn num(value: Option<&str>) -> Option<f64> {
    value
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

fn ratio(part: f64, total: f64) -> Option<f64> {
    (total > 0.0).then_some(part / total)
}

fn pg_name(schema: &str, name: &str) -> String {
    let schema = quote_ident(schema, SqlDialect::Postgres).unwrap_or_else(|_| schema.into());
    let name = quote_ident(name, SqlDialect::Postgres).unwrap_or_else(|_| name.into());
    format!("{schema}.{name}")
}

fn my_name(name: &str) -> String {
    quote_ident(name, SqlDialect::Mysql).unwrap_or_else(|_| name.into())
}

fn pct(value: f64) -> String {
    format!("{:.1}%", value * 100.0)
}

// ---------------------------------------------------------------- Postgres

pub const PG_DATABASES_SQL: &str = "SELECT datname AS name, pg_database_size(oid) AS size_bytes \
    FROM pg_database WHERE NOT datistemplate AND datallowconn \
    AND has_database_privilege(oid, 'CONNECT') ORDER BY datname";

/// One row of server and database counters.
pub const PG_OVERVIEW_SQL: &str = "SELECT current_setting('server_version') AS server_version, \
floor(extract(epoch FROM now() - pg_postmaster_start_time()))::bigint AS uptime_secs, \
pg_database_size(current_database()) AS size_bytes, \
(SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend') AS connections, \
(SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend' AND state = 'active') AS active_connections, \
(SELECT count(*) FROM pg_stat_activity WHERE state LIKE 'idle in transaction%') AS idle_in_transaction, \
current_setting('max_connections')::int AS max_connections, \
d.xact_commit, d.xact_rollback, d.blks_read, d.blks_hit, d.tup_returned, d.tup_fetched, \
d.tup_inserted, d.tup_updated, d.tup_deleted, d.deadlocks, d.temp_bytes, d.conflicts, \
(SELECT count(*) FROM pg_stat_user_tables) AS tables, \
(SELECT count(*) FROM pg_locks WHERE NOT granted) AS waiting_locks, \
(SELECT coalesce(max(extract(epoch FROM now() - query_start)), 0)::bigint FROM pg_stat_activity \
 WHERE state = 'active' AND backend_type = 'client backend' AND pid <> pg_backend_pid()) AS longest_query_secs, \
EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements') AS stat_statements \
FROM pg_stat_database d WHERE d.datname = current_database()";

/// Tables and views with sizes and activity.
pub const PG_TABLES_SQL: &str = "SELECT n.nspname AS schema, c.relname AS name, \
CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' WHEN 'v' THEN 'view' \
WHEN 'm' THEN 'materialized view' WHEN 'f' THEN 'foreign table' ELSE c.relkind::text END AS kind, \
greatest(c.reltuples, 0)::bigint AS rows_estimate, \
pg_total_relation_size(c.oid) AS total_bytes, pg_indexes_size(c.oid) AS index_bytes, \
s.seq_scan, s.idx_scan, s.n_dead_tup AS dead_rows, \
greatest(s.last_vacuum, s.last_autovacuum) AS last_vacuum, \
greatest(s.last_analyze, s.last_autoanalyze) AS last_analyze \
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
LEFT JOIN pg_stat_user_tables s ON s.relid = c.oid \
WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' \
ORDER BY n.nspname, c.relname LIMIT 2000";

/// Columns of one table; `$SCHEMA` and `$TABLE` are replaced by literals.
pub const PG_COLUMNS_SQL: &str =
    "SELECT a.attname AS name, format_type(a.atttypid, a.atttypmod) AS data_type, \
NOT a.attnotnull AS nullable, pg_get_expr(d.adbin, d.adrelid) AS default_value, \
col_description(a.attrelid, a.attnum) AS comment \
FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
WHERE a.attrelid = (quote_ident($SCHEMA) || '.' || quote_ident($TABLE))::regclass \
AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum";

/// Indexes of one table.
pub const PG_INDEXES_SQL: &str = "SELECT c.relname AS name, pg_get_indexdef(i.indexrelid) AS definition, \
i.indisunique AS is_unique, i.indisprimary AS is_primary, pg_relation_size(i.indexrelid) AS size_bytes, \
s.idx_scan AS scans, i.indisvalid AS is_valid \
FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
LEFT JOIN pg_stat_user_indexes s ON s.indexrelid = i.indexrelid \
WHERE i.indrelid = (quote_ident($SCHEMA) || '.' || quote_ident($TABLE))::regclass ORDER BY c.relname";

/// Sessions on the server.
pub const PG_ACTIVITY_SQL: &str =
    "SELECT pid::text AS id, usename AS user_name, datname AS database, \
coalesce(client_addr::text, 'local') AS client, state, \
floor(extract(epoch FROM now() - coalesce(query_start, backend_start)))::bigint AS duration_secs, \
wait_event_type || coalesce(':' || wait_event, '') AS waiting_on, \
left(query, 1000) AS query, pg_blocking_pids(pid)::text AS blocked_by \
FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid() \
ORDER BY (state = 'active') DESC, duration_secs DESC NULLS LAST LIMIT 200";

/// Named Postgres checks, run one by one so a failing check does not hide the rest.
pub const PG_CHECKS: &[(&str, &str)] = &[
    (
        "seq_scan_heavy",
        "SELECT schemaname AS schema, relname AS name, seq_scan, seq_tup_read, coalesce(idx_scan, 0) AS idx_scan, n_live_tup \
FROM pg_stat_user_tables WHERE seq_scan > 50 AND n_live_tup > 10000 AND seq_scan > 10 * coalesce(idx_scan, 0) \
ORDER BY seq_tup_read DESC LIMIT 20",
    ),
    (
        "unused_index",
        "SELECT s.schemaname AS schema, s.relname AS table_name, s.indexrelname AS index_name, \
pg_relation_size(s.indexrelid) AS size_bytes FROM pg_stat_user_indexes s JOIN pg_index i ON i.indexrelid = s.indexrelid \
WHERE s.idx_scan = 0 AND NOT i.indisunique AND NOT i.indisprimary AND pg_relation_size(s.indexrelid) > 1048576 \
ORDER BY size_bytes DESC LIMIT 20",
    ),
    (
        "duplicate_index",
        "SELECT n.nspname AS schema, t.relname AS table_name, string_agg(c.relname, ',' ORDER BY c.relname) AS indexes, \
sum(pg_relation_size(c.oid)) AS size_bytes FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
JOIN pg_class t ON t.oid = i.indrelid JOIN pg_namespace n ON n.oid = t.relnamespace \
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' \
GROUP BY n.nspname, t.relname, i.indrelid, i.indkey::text, i.indclass::text, coalesce(i.indexprs::text, ''), coalesce(i.indpred::text, '') \
HAVING count(*) > 1 LIMIT 20",
    ),
    (
        "invalid_index",
        "SELECT n.nspname AS schema, c.relname AS index_name FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
JOIN pg_namespace n ON n.oid = c.relnamespace WHERE NOT i.indisvalid LIMIT 20",
    ),
    (
        "fk_without_index",
        "SELECT n.nspname AS schema, t.relname AS table_name, c.conname AS constraint_name, \
string_agg(a.attname, ',' ORDER BY x.n) AS columns FROM pg_constraint c \
JOIN pg_class t ON t.oid = c.conrelid JOIN pg_namespace n ON n.oid = t.relnamespace \
CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS x(attnum, n) \
JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = x.attnum \
WHERE c.contype = 'f' AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
AND NOT EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.conrelid \
AND (string_to_array(i.indkey::text, ' ')::int2[])[1:array_length(c.conkey, 1)] @> c.conkey) \
GROUP BY n.nspname, t.relname, c.conname LIMIT 20",
    ),
    (
        "no_primary_key",
        "SELECT n.nspname AS schema, c.relname AS table_name, greatest(c.reltuples, 0)::bigint AS rows_estimate \
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') \
AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' \
AND NOT c.relispartition \
AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'p') LIMIT 50",
    ),
    (
        "dead_rows",
        "SELECT schemaname AS schema, relname AS name, n_live_tup, n_dead_tup, \
greatest(last_vacuum, last_autovacuum) AS last_vacuum FROM pg_stat_user_tables \
WHERE n_dead_tup > 10000 AND n_dead_tup > 0.2 * greatest(n_live_tup, 1) ORDER BY n_dead_tup DESC LIMIT 20",
    ),
    (
        "never_analyzed",
        "SELECT schemaname AS schema, relname AS name, n_live_tup FROM pg_stat_user_tables \
WHERE n_live_tup > 1000 AND last_analyze IS NULL AND last_autoanalyze IS NULL LIMIT 20",
    ),
    (
        "long_running",
        "SELECT pid, usename AS user_name, state, \
floor(extract(epoch FROM now() - coalesce(xact_start, query_start)))::bigint AS secs, left(query, 300) AS query \
FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid() \
AND ((state = 'active' AND now() - query_start > interval '30 seconds') \
OR (state LIKE 'idle in transaction%' AND now() - state_change > interval '60 seconds')) ORDER BY secs DESC LIMIT 20",
    ),
    (
        "blocked",
        "SELECT pid, pg_blocking_pids(pid)::text AS blocked_by, \
floor(extract(epoch FROM now() - query_start))::bigint AS secs, left(query, 300) AS query \
FROM pg_stat_activity WHERE cardinality(pg_blocking_pids(pid)) > 0 LIMIT 20",
    ),
];

/// Top statements by total time; needs the `pg_stat_statements` extension.
pub const PG_SLOW_QUERIES_SQL: &str = "SELECT left(query, 500) AS query, calls, \
round(total_exec_time::numeric, 1) AS total_ms, round(mean_exec_time::numeric, 2) AS mean_ms, rows \
FROM pg_stat_statements WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) \
ORDER BY total_exec_time DESC LIMIT 15";

/// Overview numbers from [`PG_OVERVIEW_SQL`].
pub fn pg_overview_stats(row: &QueryResult) -> Vec<DbStat> {
    let get = |name: &str| num(row.get(0, name));
    let mut out = Vec::new();
    let mut push = |key: &str, label: &str, value: Option<f64>, unit: &str| {
        if let Some(value) = value {
            out.push(stat(key, label, value, unit));
        }
    };
    push("connections", "Connections", get("connections"), "count");
    push(
        "active_connections",
        "Active queries",
        get("active_connections"),
        "count",
    );
    push(
        "max_connections",
        "Connection limit",
        get("max_connections"),
        "count",
    );
    push("size_bytes", "Database size", get("size_bytes"), "bytes");
    push("uptime_secs", "Uptime", get("uptime_secs"), "seconds");
    let hit = get("blks_hit").unwrap_or(0.0);
    let read = get("blks_read").unwrap_or(0.0);
    push(
        "cache_hit_ratio",
        "Cache hit ratio",
        ratio(hit, hit + read),
        "ratio",
    );
    let commit = get("xact_commit").unwrap_or(0.0);
    let rollback = get("xact_rollback").unwrap_or(0.0);
    push(
        "commits",
        "Transactions committed",
        get("xact_commit"),
        "count",
    );
    push(
        "rollbacks",
        "Transactions rolled back",
        get("xact_rollback"),
        "count",
    );
    push(
        "rollback_ratio",
        "Rollback ratio",
        ratio(rollback, commit + rollback),
        "ratio",
    );
    push("rows_read", "Rows read", get("tup_fetched"), "count");
    push(
        "rows_inserted",
        "Rows inserted",
        get("tup_inserted"),
        "count",
    );
    push("rows_updated", "Rows updated", get("tup_updated"), "count");
    push("rows_deleted", "Rows deleted", get("tup_deleted"), "count");
    push("deadlocks", "Deadlocks", get("deadlocks"), "count");
    push(
        "temp_bytes",
        "Temporary file bytes",
        get("temp_bytes"),
        "bytes",
    );
    push(
        "idle_in_transaction",
        "Idle in transaction",
        get("idle_in_transaction"),
        "count",
    );
    push(
        "waiting_locks",
        "Waiting locks",
        get("waiting_locks"),
        "count",
    );
    push(
        "longest_query_secs",
        "Longest running query",
        get("longest_query_secs"),
        "seconds",
    );
    push("tables", "Tables", get("tables"), "count");
    out
}

/// Findings from the overview row (no extra queries).
pub fn pg_overview_findings(row: &QueryResult) -> Vec<DbFinding> {
    let get = |name: &str| num(row.get(0, name));
    let mut out = Vec::new();
    let hit = get("blks_hit").unwrap_or(0.0);
    let read = get("blks_read").unwrap_or(0.0);
    if hit + read > 100_000.0 {
        if let Some(ratio) = ratio(hit, hit + read).filter(|r| *r < 0.95) {
            out.push(DbFinding::new(
                if ratio < 0.85 { "warning" } else { "info" },
                "performance",
                "cache_hit_ratio",
                format!("Cache hit ratio is {}", pct(ratio)),
                "Many reads go to disk instead of shared buffers. Add indexes for frequent filters, or give the database more memory and raise shared_buffers (about 25% of its memory limit).".into(),
            )
            .suggest("ALTER SYSTEM SET shared_buffers = '256MB'; -- then restart the database"));
        }
    }
    if let (Some(connections), Some(max)) = (get("connections"), get("max_connections")) {
        if max > 0.0 && connections / max >= 0.8 {
            out.push(DbFinding::new(
                if connections / max >= 0.95 { "critical" } else { "warning" },
                "capacity",
                "connections_near_limit",
                format!("{connections:.0} of {max:.0} connections in use"),
                "New clients will be refused when the limit is reached. Use a connection pool in the app (or PgBouncer), close idle sessions, or raise max_connections.".into(),
            ));
        }
    }
    if let Some(idle) = get("idle_in_transaction").filter(|v| *v > 0.0) {
        out.push(DbFinding::new(
            "warning",
            "reliability",
            "idle_in_transaction",
            format!("{idle:.0} session(s) idle inside a transaction"),
            "Open transactions hold locks and stop VACUUM from cleaning up. Fix the app so it commits or rolls back, or set idle_in_transaction_session_timeout.".into(),
        )
        .suggest("ALTER SYSTEM SET idle_in_transaction_session_timeout = '5min'; SELECT pg_reload_conf();"));
    }
    if let Some(deadlocks) = get("deadlocks").filter(|v| *v > 0.0) {
        out.push(DbFinding::new(
            "info",
            "reliability",
            "deadlocks",
            format!("{deadlocks:.0} deadlock(s) since statistics were reset"),
            "Transactions locked rows in different orders. Make writers touch rows in the same order and keep transactions short.".into(),
        ));
    }
    if let Some(temp) = get("temp_bytes").filter(|v| *v > 1024.0 * 1024.0 * 1024.0) {
        out.push(DbFinding::new(
            "info",
            "performance",
            "temp_files",
            format!("{:.1} GiB written to temporary files", temp / 1024.0 / 1024.0 / 1024.0),
            "Sorts and hashes spilled to disk. Raise work_mem for the heavy queries or add indexes that return rows already ordered.".into(),
        )
        .suggest("ALTER SYSTEM SET work_mem = '16MB'; SELECT pg_reload_conf();"));
    }
    if row.get(0, "stat_statements") == Some("f") {
        out.push(DbFinding::new(
            "info",
            "performance",
            "stat_statements_missing",
            "Per-query statistics are off".into(),
            "Install pg_stat_statements to see the slowest queries here: add shared_preload_libraries = 'pg_stat_statements' to the server command, restart, then create the extension.".into(),
        )
        .suggest("CREATE EXTENSION IF NOT EXISTS pg_stat_statements;"));
    }
    out
}

/// Findings from one named check in [`PG_CHECKS`].
pub fn pg_check_findings(check: &str, result: &QueryResult) -> Vec<DbFinding> {
    result
        .records()
        .into_iter()
        .filter_map(|row| {
            let text = |name: &str| row.get(name).copied().flatten().unwrap_or("");
            let schema = text("schema");
            Some(match check {
                "seq_scan_heavy" => {
                    let table = pg_name(schema, text("name"));
                    DbFinding::new(
                        "warning",
                        "indexes",
                        check,
                        format!("{table} is read mostly by full scans"),
                        format!(
                            "{} sequential scans read {} rows, against {} index scans, on a table of about {} rows. A query filters on columns with no index.",
                            text("seq_scan"), text("seq_tup_read"), text("idx_scan"), text("n_live_tup")
                        ),
                    )
                    .object(table.clone())
                    .suggest(format!(
                        "-- find the filtered column with EXPLAIN on the slow query, then:\nCREATE INDEX CONCURRENTLY ON {table} (column_name);"
                    ))
                }
                "unused_index" => {
                    let index = pg_name(schema, text("index_name"));
                    let size = num(Some(text("size_bytes"))).unwrap_or(0.0) / 1_048_576.0;
                    DbFinding::new(
                        "info",
                        "indexes",
                        check,
                        format!("{index} has never been used"),
                        format!(
                            "The index on {} takes {size:.1} MiB and slows every write, but no query used it since statistics were reset. Check replicas and rare reports before dropping it.",
                            pg_name(schema, text("table_name"))
                        ),
                    )
                    .object(index.clone())
                    .suggest(format!("DROP INDEX CONCURRENTLY {index};"))
                }
                "duplicate_index" => {
                    let indexes: Vec<String> = text("indexes").split(',').map(|i| pg_name(schema, i)).collect();
                    let keep = indexes.first().cloned().unwrap_or_default();
                    let extra = indexes.get(1).cloned().unwrap_or_default();
                    DbFinding::new(
                        "warning",
                        "indexes",
                        check,
                        format!("Duplicate indexes on {}", pg_name(schema, text("table_name"))),
                        format!("{} index the same columns the same way. Keep {keep} and drop the others.", indexes.join(", ")),
                    )
                    .object(indexes.join(", "))
                    .suggest(format!("DROP INDEX CONCURRENTLY {extra};"))
                }
                "invalid_index" => {
                    let index = pg_name(schema, text("index_name"));
                    DbFinding::new(
                        "warning",
                        "indexes",
                        check,
                        format!("{index} is invalid"),
                        "A CREATE INDEX CONCURRENTLY failed or was cancelled. The index is maintained on writes but never used for reads. Rebuild it.".into(),
                    )
                    .object(index.clone())
                    .suggest(format!("REINDEX INDEX CONCURRENTLY {index};"))
                }
                "fk_without_index" => {
                    let table = pg_name(schema, text("table_name"));
                    let columns: Vec<String> = text("columns")
                        .split(',')
                        .map(|c| quote_ident(c, SqlDialect::Postgres).unwrap_or_else(|_| c.into()))
                        .collect();
                    DbFinding::new(
                        "warning",
                        "indexes",
                        check,
                        format!("Foreign key {} on {table} has no index", text("constraint_name")),
                        "Deleting or updating a referenced row scans this whole table and locks it. Joins on the key are slow too.".into(),
                    )
                    .object(table.clone())
                    .suggest(format!("CREATE INDEX CONCURRENTLY ON {table} ({});", columns.join(", ")))
                }
                "no_primary_key" => {
                    let table = pg_name(schema, text("table_name"));
                    DbFinding::new(
                        "info",
                        "schema",
                        check,
                        format!("{table} has no primary key"),
                        "Rows cannot be addressed reliably, logical replication cannot update them, and duplicate rows go unnoticed.".into(),
                    )
                    .object(table.clone())
                    .suggest(format!("ALTER TABLE {table} ADD COLUMN id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY;"))
                }
                "dead_rows" => {
                    let table = pg_name(schema, text("name"));
                    DbFinding::new(
                        "warning",
                        "maintenance",
                        check,
                        format!("{table} has many dead rows"),
                        format!(
                            "{} dead rows against {} live ones (last vacuum: {}). Scans read the dead rows too.",
                            text("n_dead_tup"), text("n_live_tup"), row.get("last_vacuum").copied().flatten().unwrap_or("never")
                        ),
                    )
                    .object(table.clone())
                    .suggest(format!("VACUUM (ANALYZE) {table};"))
                }
                "never_analyzed" => {
                    let table = pg_name(schema, text("name"));
                    DbFinding::new(
                        "info",
                        "maintenance",
                        check,
                        format!("{table} has no planner statistics"),
                        "The planner guesses row counts for this table and may pick slow plans.".into(),
                    )
                    .object(table.clone())
                    .suggest(format!("ANALYZE {table};"))
                }
                "long_running" => {
                    let pid = text("pid");
                    DbFinding::new(
                        "warning",
                        "performance",
                        check,
                        format!("Session {pid} has been {} for {}s", text("state"), text("secs")),
                        format!("User {}: {}", text("user_name"), text("query")),
                    )
                    .object(format!("pid {pid}"))
                    .suggest(format!("SELECT pg_cancel_backend({pid}); -- or pg_terminate_backend({pid}) to close the session"))
                }
                "blocked" => {
                    let pid = text("pid");
                    DbFinding::new(
                        "warning",
                        "performance",
                        check,
                        format!("Session {pid} is waiting on locks held by {}", text("blocked_by")),
                        format!("Waiting {}s: {}", text("secs"), text("query")),
                    )
                    .object(format!("pid {pid}"))
                }
                _ => return None,
            })
        })
        .collect()
}

// ------------------------------------------------------------------ MySQL

/// Size and table count of the default database.
pub const MYSQL_SIZE_SQL: &str =
    "SELECT COALESCE(SUM(data_length + index_length), 0) AS size_bytes, COUNT(*) AS tables \
FROM information_schema.tables WHERE table_schema = DATABASE()";
pub const MYSQL_STATUS_SQL: &str = "SHOW GLOBAL STATUS";
pub const MYSQL_VARIABLES_SQL: &str = "SHOW GLOBAL VARIABLES WHERE Variable_name IN \
('max_connections', 'version', 'version_comment', 'slow_query_log', 'long_query_time', 'innodb_buffer_pool_size', 'performance_schema')";

pub const MYSQL_TABLES_SQL: &str = "SELECT table_schema AS `schema`, table_name AS name, \
LOWER(table_type) AS kind, table_rows AS rows_estimate, data_length + index_length AS total_bytes, \
index_length AS index_bytes, data_free AS free_bytes, engine, update_time AS last_update \
FROM information_schema.tables WHERE table_schema = DATABASE() ORDER BY table_name LIMIT 2000";

pub const MYSQL_COLUMNS_SQL: &str = "SELECT column_name AS name, column_type AS data_type, \
is_nullable = 'YES' AS nullable, column_default AS default_value, column_comment AS comment \
FROM information_schema.columns WHERE table_schema = DATABASE() AND table_name = $TABLE ORDER BY ordinal_position";

pub const MYSQL_INDEXES_SQL: &str = "SELECT index_name AS name, \
CONCAT(IF(non_unique = 0, 'UNIQUE ', ''), 'INDEX ', index_name, ' (', GROUP_CONCAT(column_name ORDER BY seq_in_index SEPARATOR ', '), ')') AS definition, \
non_unique = 0 AS is_unique, index_name = 'PRIMARY' AS is_primary, NULL AS size_bytes, NULL AS scans, 1 AS is_valid \
FROM information_schema.statistics WHERE table_schema = DATABASE() AND table_name = $TABLE \
GROUP BY index_name, non_unique ORDER BY index_name";

pub const MYSQL_ACTIVITY_SQL: &str = "SELECT CAST(id AS CHAR) AS id, user AS user_name, db AS `database`, host AS client, \
command AS state, time AS duration_secs, state AS waiting_on, LEFT(info, 1000) AS query, NULL AS blocked_by \
FROM information_schema.processlist WHERE id <> CONNECTION_ID() ORDER BY command = 'Sleep', time DESC LIMIT 200";

pub const MYSQL_CHECKS: &[(&str, &str)] = &[
    (
        "no_primary_key",
        "SELECT t.table_name AS table_name, t.table_rows AS rows_estimate FROM information_schema.tables t \
WHERE t.table_schema = DATABASE() AND t.table_type = 'BASE TABLE' AND NOT EXISTS (SELECT 1 FROM information_schema.table_constraints c \
WHERE c.table_schema = t.table_schema AND c.table_name = t.table_name AND c.constraint_type = 'PRIMARY KEY') LIMIT 50",
    ),
    (
        "fragmented",
        "SELECT table_name AS table_name, data_free AS free_bytes, data_length + index_length AS total_bytes \
FROM information_schema.tables WHERE table_schema = DATABASE() AND data_free > 104857600 \
AND data_free > 0.2 * (data_length + index_length) ORDER BY data_free DESC LIMIT 20",
    ),
    (
        "long_running",
        "SELECT id AS pid, user AS user_name, command AS state, time AS secs, LEFT(info, 300) AS query \
FROM information_schema.processlist WHERE command NOT IN ('Sleep', 'Daemon', 'Binlog Dump') AND time > 30 \
AND id <> CONNECTION_ID() ORDER BY time DESC LIMIT 20",
    ),
    (
        "unused_index",
        "SELECT object_name AS table_name, index_name AS index_name FROM performance_schema.table_io_waits_summary_by_index_usage \
WHERE object_schema = DATABASE() AND index_name IS NOT NULL AND index_name <> 'PRIMARY' AND count_star = 0 \
ORDER BY object_name LIMIT 30",
    ),
    (
        "duplicate_index",
        "SELECT table_name AS table_name, redundant_index_name AS index_name, dominant_index_name AS dominant_index \
FROM sys.schema_redundant_indexes WHERE table_schema = DATABASE() LIMIT 20",
    ),
];

/// Top statement digests; needs performance_schema.
pub const MYSQL_SLOW_QUERIES_SQL: &str = "SELECT LEFT(digest_text, 500) AS query, count_star AS calls, \
ROUND(sum_timer_wait / 1000000000, 1) AS total_ms, ROUND(avg_timer_wait / 1000000000, 2) AS mean_ms, \
sum_rows_examined AS rows_examined, sum_rows_sent AS rows_sent, sum_no_index_used AS no_index_used \
FROM performance_schema.events_statements_summary_by_digest WHERE schema_name = DATABASE() \
ORDER BY sum_timer_wait DESC LIMIT 15";

/// Overview numbers from `SHOW GLOBAL STATUS`, the variables, and the size row.
pub fn mysql_overview_stats(
    status: &BTreeMap<String, String>,
    variables: &BTreeMap<String, String>,
    size: &QueryResult,
) -> Vec<DbStat> {
    let s = |name: &str| num(status.get(name).map(String::as_str));
    let mut out = Vec::new();
    let mut push = |key: &str, label: &str, value: Option<f64>, unit: &str| {
        if let Some(value) = value {
            out.push(stat(key, label, value, unit));
        }
    };
    push(
        "connections",
        "Connections",
        s("Threads_connected"),
        "count",
    );
    push(
        "active_connections",
        "Running threads",
        s("Threads_running"),
        "count",
    );
    push(
        "max_connections",
        "Connection limit",
        num(variables.get("max_connections").map(String::as_str)),
        "count",
    );
    push(
        "max_used_connections",
        "Peak connections",
        s("Max_used_connections"),
        "count",
    );
    push(
        "size_bytes",
        "Database size",
        num(size.get(0, "size_bytes")),
        "bytes",
    );
    push("tables", "Tables", num(size.get(0, "tables")), "count");
    push("uptime_secs", "Uptime", s("Uptime"), "seconds");
    let requests = s("Innodb_buffer_pool_read_requests").unwrap_or(0.0);
    let disk = s("Innodb_buffer_pool_reads").unwrap_or(0.0);
    push(
        "cache_hit_ratio",
        "Buffer pool hit ratio",
        ratio(requests - disk, requests),
        "ratio",
    );
    push("queries", "Queries", s("Questions"), "count");
    push("selects", "SELECT statements", s("Com_select"), "count");
    push("inserts", "INSERT statements", s("Com_insert"), "count");
    push("updates", "UPDATE statements", s("Com_update"), "count");
    push("deletes", "DELETE statements", s("Com_delete"), "count");
    push("slow_queries", "Slow queries", s("Slow_queries"), "count");
    push(
        "aborted_connects",
        "Failed connections",
        s("Aborted_connects"),
        "count",
    );
    push(
        "bytes_received",
        "Bytes received",
        s("Bytes_received"),
        "bytes",
    );
    push("bytes_sent", "Bytes sent", s("Bytes_sent"), "bytes");
    let tmp = s("Created_tmp_tables").unwrap_or(0.0);
    push(
        "tmp_disk_ratio",
        "Temp tables on disk",
        ratio(s("Created_tmp_disk_tables").unwrap_or(0.0), tmp),
        "ratio",
    );
    push(
        "row_lock_waits",
        "Row lock waits",
        s("Innodb_row_lock_waits"),
        "count",
    );
    out
}

pub fn mysql_overview_findings(
    status: &BTreeMap<String, String>,
    variables: &BTreeMap<String, String>,
) -> Vec<DbFinding> {
    let s = |name: &str| num(status.get(name).map(String::as_str));
    let v = |name: &str| variables.get(name).map(String::as_str);
    let mut out = Vec::new();
    let requests = s("Innodb_buffer_pool_read_requests").unwrap_or(0.0);
    let disk = s("Innodb_buffer_pool_reads").unwrap_or(0.0);
    if requests > 100_000.0 {
        if let Some(hit) = ratio(requests - disk, requests).filter(|r| *r < 0.95) {
            out.push(DbFinding::new(
                if hit < 0.85 { "warning" } else { "info" },
                "performance",
                "cache_hit_ratio",
                format!("Buffer pool hit ratio is {}", pct(hit)),
                "Many reads go to disk. Raise innodb_buffer_pool_size (up to about 70% of the database's memory limit) or add indexes.".into(),
            )
            .suggest("SET GLOBAL innodb_buffer_pool_size = 268435456;"));
        }
    }
    if let (Some(used), Some(max)) = (s("Threads_connected"), num(v("max_connections"))) {
        if max > 0.0 && used / max >= 0.8 {
            out.push(DbFinding::new(
                if used / max >= 0.95 { "critical" } else { "warning" },
                "capacity",
                "connections_near_limit",
                format!("{used:.0} of {max:.0} connections in use"),
                "New clients will be refused at the limit. Pool connections in the app or raise max_connections.".into(),
            )
            .suggest("SET GLOBAL max_connections = 300;"));
        }
    }
    let tmp = s("Created_tmp_tables").unwrap_or(0.0);
    let tmp_disk = s("Created_tmp_disk_tables").unwrap_or(0.0);
    if tmp > 1000.0 && tmp_disk / tmp > 0.25 {
        out.push(DbFinding::new(
            "info",
            "performance",
            "tmp_disk_tables",
            format!("{} of temporary tables go to disk", pct(tmp_disk / tmp)),
            "GROUP BY, ORDER BY or DISTINCT queries need more memory than tmp_table_size allows, or select TEXT/BLOB columns.".into(),
        ));
    }
    if v("slow_query_log").is_some_and(|value| value.eq_ignore_ascii_case("OFF")) {
        out.push(
            DbFinding::new(
                "info",
                "performance",
                "slow_log_off",
                "The slow query log is off".into(),
                "Turn it on to record queries slower than long_query_time.".into(),
            )
            .suggest("SET GLOBAL slow_query_log = 'ON'; SET GLOBAL long_query_time = 1;"),
        );
    }
    if v("performance_schema").is_some_and(|value| value.eq_ignore_ascii_case("OFF")) {
        out.push(DbFinding::new(
            "info",
            "performance",
            "performance_schema_off",
            "performance_schema is off".into(),
            "Per-query statistics and unused-index checks need it. Start the server with --performance-schema=ON.".into(),
        ));
    }
    if let Some(aborted) = s("Aborted_connects").filter(|v| *v > 100.0) {
        out.push(DbFinding::new(
            "info",
            "reliability",
            "aborted_connects",
            format!("{aborted:.0} failed connection attempts"),
            "Clients used a wrong password, timed out, or were refused. Check app credentials and network.".into(),
        ));
    }
    out
}

pub fn mysql_check_findings(check: &str, result: &QueryResult, uptime_secs: f64) -> Vec<DbFinding> {
    if check == "unused_index" && uptime_secs < 86_400.0 {
        return Vec::new();
    }
    result
        .records()
        .into_iter()
        .filter_map(|row| {
            let text = |name: &str| row.get(name).copied().flatten().unwrap_or("");
            let table = my_name(text("table_name"));
            Some(match check {
                "no_primary_key" => DbFinding::new(
                    "warning",
                    "schema",
                    check,
                    format!("{table} has no primary key"),
                    "InnoDB adds a hidden key that replication and tools cannot use; row-based replication may scan the whole table for each change.".into(),
                )
                .object(table.clone())
                .suggest(format!("ALTER TABLE {table} ADD COLUMN id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY FIRST;")),
                "fragmented" => DbFinding::new(
                    "info",
                    "maintenance",
                    check,
                    format!("{table} has unused space"),
                    format!("{} bytes free inside {} bytes. Rebuilding returns it to the disk (locks the table briefly).", text("free_bytes"), text("total_bytes")),
                )
                .object(table.clone())
                .suggest(format!("OPTIMIZE TABLE {table};")),
                "long_running" => {
                    let pid = text("pid");
                    DbFinding::new(
                        "warning",
                        "performance",
                        check,
                        format!("Thread {pid} has been running for {}s", text("secs")),
                        format!("User {} ({}): {}", text("user_name"), text("state"), text("query")),
                    )
                    .object(format!("thread {pid}"))
                    .suggest(format!("KILL QUERY {pid};"))
                }
                "unused_index" => {
                    let index = my_name(text("index_name"));
                    DbFinding::new(
                        "info",
                        "indexes",
                        check,
                        format!("Index {index} on {table} is unused"),
                        "No query used it since the server started. It still slows every write.".into(),
                    )
                    .object(format!("{table}.{index}"))
                    .suggest(format!("ALTER TABLE {table} DROP INDEX {index};"))
                }
                "duplicate_index" => {
                    let index = my_name(text("index_name"));
                    DbFinding::new(
                        "warning",
                        "indexes",
                        check,
                        format!("Index {index} on {table} is redundant"),
                        format!("{} already covers the same columns.", text("dominant_index")),
                    )
                    .object(format!("{table}.{index}"))
                    .suggest(format!("ALTER TABLE {table} DROP INDEX {index};"))
                }
                _ => return None,
            })
        })
        .collect()
}

/// Statements that read many rows per row returned without an index.
pub fn mysql_slow_query_findings(result: &QueryResult) -> Vec<DbFinding> {
    result
        .records()
        .into_iter()
        .filter_map(|row| {
            let examined = num(row.get("rows_examined").copied().flatten())?;
            let sent = num(row.get("rows_sent").copied().flatten()).unwrap_or(0.0).max(1.0);
            let no_index = num(row.get("no_index_used").copied().flatten()).unwrap_or(0.0);
            (no_index > 0.0 && examined / sent > 100.0 && examined > 100_000.0).then(|| {
                let query = row.get("query").copied().flatten().unwrap_or("");
                DbFinding::new(
                    "warning",
                    "indexes",
                    "query_without_index",
                    "A frequent query scans without an index".into(),
                    format!("Examined {examined:.0} rows to return {sent:.0}: {query}"),
                )
                .suggest("-- run EXPLAIN on the query, then add an index on the filtered columns:\nALTER TABLE table_name ADD INDEX idx_column (column_name);")
            })
        })
        .collect()
}

// ------------------------------------------------------------------ Redis

pub fn redis_overview_stats(info: &BTreeMap<String, String>) -> Vec<DbStat> {
    let g = |name: &str| num(info.get(name).map(String::as_str));
    let mut out = Vec::new();
    let mut push = |key: &str, label: &str, value: Option<f64>, unit: &str| {
        if let Some(value) = value {
            out.push(stat(key, label, value, unit));
        }
    };
    push(
        "connections",
        "Connected clients",
        g("connected_clients"),
        "count",
    );
    push(
        "blocked_clients",
        "Blocked clients",
        g("blocked_clients"),
        "count",
    );
    push("max_connections", "Client limit", g("maxclients"), "count");
    push("used_memory", "Memory used", g("used_memory"), "bytes");
    push(
        "used_memory_peak",
        "Peak memory",
        g("used_memory_peak"),
        "bytes",
    );
    push("maxmemory", "Memory limit", g("maxmemory"), "bytes");
    push(
        "fragmentation_ratio",
        "Fragmentation",
        g("mem_fragmentation_ratio"),
        "ratio",
    );
    push(
        "ops_per_sec",
        "Operations per second",
        g("instantaneous_ops_per_sec"),
        "count",
    );
    push(
        "commands",
        "Commands processed",
        g("total_commands_processed"),
        "count",
    );
    let hits = g("keyspace_hits").unwrap_or(0.0);
    let misses = g("keyspace_misses").unwrap_or(0.0);
    push(
        "cache_hit_ratio",
        "Hit ratio",
        ratio(hits, hits + misses),
        "ratio",
    );
    push("evicted_keys", "Evicted keys", g("evicted_keys"), "count");
    push("expired_keys", "Expired keys", g("expired_keys"), "count");
    let (keys, expires) = redis_keyspace_totals(info);
    push("keys", "Keys", Some(keys), "count");
    push("keys_with_ttl", "Keys with TTL", Some(expires), "count");
    push("uptime_secs", "Uptime", g("uptime_in_seconds"), "seconds");
    push(
        "net_input_bytes",
        "Network in",
        g("total_net_input_bytes"),
        "bytes",
    );
    push(
        "net_output_bytes",
        "Network out",
        g("total_net_output_bytes"),
        "bytes",
    );
    push(
        "rejected_connections",
        "Rejected connections",
        g("rejected_connections"),
        "count",
    );
    out
}

/// Total keys and keys with an expiry across `db0`, `db1`, ….
pub fn redis_keyspace_totals(info: &BTreeMap<String, String>) -> (f64, f64) {
    info.iter()
        .filter(|(key, _)| {
            key.starts_with("db") && key[2..].bytes().all(|b| b.is_ascii_digit()) && key.len() > 2
        })
        .map(|(_, value)| super::output::redis_info_fields(value))
        .fold((0.0, 0.0), |(keys, expires), fields| {
            (
                keys + num(fields.get("keys").map(String::as_str)).unwrap_or(0.0),
                expires + num(fields.get("expires").map(String::as_str)).unwrap_or(0.0),
            )
        })
}

pub fn redis_findings(info: &BTreeMap<String, String>, slowlog_len: usize) -> Vec<DbFinding> {
    let g = |name: &str| num(info.get(name).map(String::as_str));
    let s = |name: &str| info.get(name).map(String::as_str);
    let mut out = Vec::new();
    let hits = g("keyspace_hits").unwrap_or(0.0);
    let misses = g("keyspace_misses").unwrap_or(0.0);
    if hits + misses > 1000.0 {
        if let Some(hit) = ratio(hits, hits + misses).filter(|r| *r < 0.8) {
            out.push(DbFinding::new(
                if hit < 0.5 { "warning" } else { "info" },
                "performance",
                "cache_hit_ratio",
                format!("Hit ratio is {}", pct(hit)),
                "Many reads ask for keys that do not exist. Check key names and TTLs, or warm the cache.".into(),
            ));
        }
    }
    if g("maxmemory") == Some(0.0) {
        out.push(DbFinding::new(
            "warning",
            "capacity",
            "no_maxmemory",
            "No memory limit is set".into(),
            "Redis grows until the container's memory limit kills it. Set maxmemory below that limit and choose an eviction policy.".into(),
        )
        .suggest("CONFIG SET maxmemory 256mb\nCONFIG SET maxmemory-policy allkeys-lru"));
    }
    if let (Some(used), Some(max)) = (g("used_memory"), g("maxmemory")) {
        if max > 0.0 && used / max > 0.9 {
            out.push(DbFinding::new(
                "warning",
                "capacity",
                "memory_near_limit",
                format!("Memory is {} of the limit", pct(used / max)),
                format!(
                    "Policy {}: keys will be evicted or writes refused.",
                    s("maxmemory_policy").unwrap_or("unknown")
                ),
            ));
        }
    }
    if let Some(evicted) = g("evicted_keys").filter(|v| *v > 0.0) {
        out.push(DbFinding::new(
            "info",
            "capacity",
            "evictions",
            format!("{evicted:.0} keys evicted"),
            "Redis removed keys to stay under maxmemory. Raise the limit if those keys matter."
                .into(),
        ));
    }
    let used = g("used_memory").unwrap_or(0.0);
    if let Some(fragmentation) = g("mem_fragmentation_ratio") {
        if fragmentation > 1.5 && used > 100.0 * 1024.0 * 1024.0 {
            out.push(DbFinding::new(
                "info",
                "maintenance",
                "fragmentation",
                format!("Memory fragmentation is {fragmentation:.2}"),
                "The process holds more memory than its data needs. Active defragmentation can return it.".into(),
            )
            .suggest("CONFIG SET activedefrag yes\nMEMORY PURGE"));
        } else if fragmentation < 1.0 && used > 100.0 * 1024.0 * 1024.0 {
            out.push(DbFinding::new(
                "critical",
                "capacity",
                "swapping",
                format!("Memory fragmentation is {fragmentation:.2}"),
                "Below 1 means part of the data is swapped to disk, which makes Redis very slow. Give the container more memory or lower maxmemory.".into(),
            ));
        }
    }
    if s("rdb_last_bgsave_status").is_some_and(|v| v != "ok") {
        out.push(DbFinding::new(
            "critical",
            "reliability",
            "rdb_failed",
            "The last snapshot failed".into(),
            "Data written since the last good snapshot would be lost on restart. Check disk space and the logs.".into(),
        )
        .suggest("BGSAVE"));
    }
    if s("aof_last_write_status").is_some_and(|v| v != "ok") {
        out.push(DbFinding::new(
            "critical",
            "reliability",
            "aof_failed",
            "The append-only file cannot be written".into(),
            "Check disk space on the server and the database logs.".into(),
        ));
    }
    if let Some(rejected) = g("rejected_connections").filter(|v| *v > 0.0) {
        out.push(DbFinding::new(
            "warning",
            "capacity",
            "rejected_connections",
            format!("{rejected:.0} connections rejected"),
            "Clients hit maxclients. Reuse connections in the app or raise maxclients.".into(),
        ));
    }
    let (keys, expires) = redis_keyspace_totals(info);
    if keys > 100_000.0 && expires / keys < 0.1 && g("maxmemory") == Some(0.0) {
        out.push(DbFinding::new(
            "info",
            "capacity",
            "keys_without_ttl",
            format!("{} of {keys:.0} keys have no TTL", pct(1.0 - expires / keys)),
            "Cache keys without an expiry accumulate forever. Set TTLs where the data can be rebuilt.".into(),
        ));
    }
    if slowlog_len > 0 {
        out.push(DbFinding::new(
            "info",
            "performance",
            "slowlog",
            format!("{slowlog_len} slow command(s) recorded"),
            "See the slow commands below. Large KEYS, SMEMBERS, HGETALL or LRANGE 0 -1 on big keys are the usual cause.".into(),
        )
        .suggest("SLOWLOG RESET"));
    }
    out
}

/// Sort findings: critical first, then warnings, then info.
pub fn sort_findings(findings: &mut [DbFinding]) {
    let rank = |severity: &str| match severity {
        "critical" => 0,
        "warning" => 1,
        _ => 2,
    };
    findings.sort_by_key(|finding| rank(&finding.severity));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(columns: &[&str], rows: &[&[&str]]) -> QueryResult {
        QueryResult {
            columns: columns.iter().map(|c| (*c).to_owned()).collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|v| (!v.is_empty()).then(|| (*v).to_owned()))
                        .collect()
                })
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn postgres_overview_numbers_and_findings() {
        let row = result(
            &[
                "connections",
                "max_connections",
                "blks_hit",
                "blks_read",
                "xact_commit",
                "xact_rollback",
                "idle_in_transaction",
                "stat_statements",
                "deadlocks",
            ],
            &[&["90", "100", "800000", "200000", "100", "0", "2", "f", "0"]],
        );
        let stats = pg_overview_stats(&row);
        let hit = stats.iter().find(|s| s.key == "cache_hit_ratio").unwrap();
        assert!((hit.value - 0.8).abs() < 1e-9);
        let findings = pg_overview_findings(&row);
        let checks: Vec<&str> = findings.iter().map(|f| f.check.as_str()).collect();
        assert_eq!(
            checks,
            [
                "cache_hit_ratio",
                "connections_near_limit",
                "idle_in_transaction",
                "stat_statements_missing"
            ]
        );
        assert_eq!(findings[0].severity, "warning");
    }

    #[test]
    fn postgres_checks_quote_names_in_suggestions() {
        let fk = result(
            &["schema", "table_name", "constraint_name", "columns"],
            &[&["public", "Order Items", "fk", "order_id,line"]],
        );
        let findings = pg_check_findings("fk_without_index", &fk);
        assert_eq!(
            findings[0].suggestion.as_deref(),
            Some(
                "CREATE INDEX CONCURRENTLY ON \"public\".\"Order Items\" (\"order_id\", \"line\");"
            )
        );
        let unused = result(
            &["schema", "table_name", "index_name", "size_bytes"],
            &[&["public", "t", "t_a_idx", "2097152"]],
        );
        assert_eq!(
            pg_check_findings("unused_index", &unused)[0]
                .suggestion
                .as_deref(),
            Some("DROP INDEX CONCURRENTLY \"public\".\"t_a_idx\";")
        );
        assert!(pg_check_findings("unknown", &unused).is_empty());
    }

    #[test]
    fn mysql_findings() {
        let status: BTreeMap<String, String> = [
            ("Innodb_buffer_pool_read_requests", "1000000"),
            ("Innodb_buffer_pool_reads", "300000"),
            ("Threads_connected", "10"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let variables: BTreeMap<String, String> =
            [("max_connections", "151"), ("slow_query_log", "OFF")]
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect();
        let checks: Vec<String> = mysql_overview_findings(&status, &variables)
            .into_iter()
            .map(|f| f.check)
            .collect();
        assert_eq!(checks, ["cache_hit_ratio", "slow_log_off"]);
        let unused = result(&["table_name", "index_name"], &[&["t", "idx"]]);
        assert!(mysql_check_findings("unused_index", &unused, 60.0).is_empty());
        assert_eq!(
            mysql_check_findings("unused_index", &unused, 200_000.0)[0]
                .suggestion
                .as_deref(),
            Some("ALTER TABLE `t` DROP INDEX `idx`;")
        );
    }

    #[test]
    fn redis_stats_and_findings() {
        let info = super::super::output::redis_info(
            "used_memory:209715200\r\nmaxmemory:0\r\nmem_fragmentation_ratio:0.8\r\nkeyspace_hits:100\r\nkeyspace_misses:1900\r\nrdb_last_bgsave_status:err\r\ndb0:keys=10,expires=2\r\ndb1:keys=5,expires=0\r\n",
        );
        assert_eq!(redis_keyspace_totals(&info), (15.0, 2.0));
        let mut findings = redis_findings(&info, 3);
        sort_findings(&mut findings);
        let checks: Vec<&str> = findings.iter().map(|f| f.check.as_str()).collect();
        assert_eq!(
            checks,
            [
                "swapping",
                "rdb_failed",
                "cache_hit_ratio",
                "no_maxmemory",
                "slowlog"
            ]
        );
        let stats = redis_overview_stats(&info);
        assert!(stats
            .iter()
            .any(|s| s.key == "cache_hit_ratio" && (s.value - 0.05).abs() < 1e-9));
    }
}
