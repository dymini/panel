//! Database console: browse, query, change and look after managed databases.
//!
//! Every call runs the database's own client inside its container
//! (`psql`, `mysql`/`mariadb`, `redis-cli`) through the server's driver, so it
//! works on local and remote servers and needs no published port. The SQL and
//! Redis rules live in `dymini_panel_core::dbconsole`; this module adds who
//! may do what:
//!
//! - People follow their role: anyone signed in may read, writes need write
//!   access.
//! - Agent grants (AI agents over MCP and the iOS app) are additionally
//!   bounded by the database's `agent_access`: `off`, `read` (default), or
//!   `read_write`. An agent can lower that setting but never raise it.
//!
//! Destructive statements (DROP, TRUNCATE, DELETE/UPDATE without WHERE,
//! FLUSHALL, …) need `confirm_destructive: true` from everyone.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use chrono::{DateTime, Utc};
use dymini_panel_core::dbconsole::{
    self as console, AgentAccess, ConsoleLimits, ConsoleLogin, DbFinding, DbStat, QueryResult,
    SqlDialect, SqlStatement, StatementKind,
};
use dymini_panel_core::{Engine, ExecSpec, NodeDriver, ToolCommand};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::audit;
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::nodes::driver_for;
use crate::state::AppState;

use super::catalog::{bad, conflict};
use super::compose_databases::{self, ComposeDatabase};
use super::databases::{load_database, DatabaseInfo};

/// Bytes of client output kept per request.
const OUTPUT_CAP: usize = 16 * 1024 * 1024;
/// Rows internal catalog queries may return.
const CATALOG_ROWS: usize = 2_000;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/v1/services/{id}/db/settings",
            get(get_settings).put(save_settings),
        )
        .route("/api/v1/services/{id}/db/overview", get(overview))
        .route("/api/v1/services/{id}/db/databases", get(databases))
        .route("/api/v1/services/{id}/db/insights", get(insights))
        .route("/api/v1/services/{id}/db/tables", get(tables))
        .route("/api/v1/services/{id}/db/table", get(table))
        .route("/api/v1/services/{id}/db/rows", get(rows))
        .route("/api/v1/services/{id}/db/query", post(query))
        .route("/api/v1/services/{id}/db/explain", post(explain))
        .route("/api/v1/services/{id}/db/execute", post(execute))
        .route("/api/v1/services/{id}/db/redis/query", post(redis_query))
        .route(
            "/api/v1/services/{id}/db/redis/execute",
            post(redis_execute),
        )
        .route("/api/v1/services/{id}/db/keys", get(keys))
        .route("/api/v1/services/{id}/db/key", get(key))
        .route("/api/v1/services/{id}/db/activity", get(activity))
        .route(
            "/api/v1/services/{id}/db/activity/{session}/cancel",
            post(cancel),
        )
}

// ------------------------------------------------------------------ views

#[derive(Serialize, ToSchema)]
pub struct DbConsoleSettings {
    /// `off`, `read`, or `read_write`: what AI agents and apps signed in with
    /// an agent grant may do with this database's data.
    pub agent_access: String,
    /// Default and maximum rows one query returns (1 to 5000).
    pub max_rows: i32,
    /// Default and maximum seconds one statement may run (1 to 300).
    pub timeout_secs: i32,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, ToSchema)]
pub struct SaveDbConsoleSettings {
    /// `off`, `read`, or `read_write`. Agents may only lower it.
    pub agent_access: Option<String>,
    pub max_rows: Option<i32>,
    pub timeout_secs: Option<i32>,
}

#[derive(Serialize, ToSchema)]
pub struct DbOverview {
    pub engine: String,
    pub version: String,
    /// Version reported by the running server.
    pub server_version: Option<String>,
    pub stats: Vec<DbStat>,
    /// Metric names with history for this engine: pass them to
    /// `GET /api/v1/metrics?service_id=…&metrics=…` (at most 8 per call).
    pub chart_metrics: Vec<String>,
    pub agent_access: String,
    pub checked_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct DbDatabaseList {
    /// Database used when an operation omits the database query parameter.
    pub default_database: String,
    pub databases: Vec<DbLogicalDatabase>,
}

#[derive(Serialize, ToSchema)]
pub struct DbLogicalDatabase {
    pub name: String,
    pub size_bytes: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct DbInsights {
    pub engine: String,
    /// Critical first, then warnings, then information.
    pub findings: Vec<DbFinding>,
    /// Slowest statements (pg_stat_statements, performance_schema, or SLOWLOG), when available.
    pub slow_queries: Option<QueryResult>,
    /// Checks that could not run, with the reason.
    pub skipped: Vec<String>,
    pub checked_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct DbTable {
    pub schema: String,
    pub name: String,
    /// `table`, `view`, `materialized view`, `base table`, …
    pub kind: String,
    pub rows_estimate: Option<i64>,
    pub total_bytes: Option<i64>,
    pub index_bytes: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct DbColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_value: Option<String>,
    pub comment: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct DbIndex {
    pub name: String,
    pub definition: String,
    pub is_unique: bool,
    pub is_primary: bool,
    pub is_valid: bool,
    pub size_bytes: Option<i64>,
    /// Index scans since statistics were reset (Postgres).
    pub scans: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct DbTableDetail {
    pub schema: String,
    pub name: String,
    pub columns: Vec<DbColumn>,
    pub indexes: Vec<DbIndex>,
}

#[derive(Deserialize, ToSchema)]
pub struct DbQueryRequest {
    /// One read-only statement (SELECT, WITH, SHOW, EXPLAIN, VALUES, TABLE, DESCRIBE).
    pub sql: String,
    pub max_rows: Option<i64>,
    pub timeout_secs: Option<i64>,
}

#[derive(Deserialize, ToSchema)]
pub struct DbExplainRequest {
    /// The statement to explain.
    pub sql: String,
    /// Run it and report real timings. Only allowed for read statements.
    pub analyze: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub struct DbQueryResponse {
    /// The statement with string literals hidden.
    pub statement: String,
    pub result: QueryResult,
    pub elapsed_ms: u64,
}

#[derive(Deserialize, ToSchema)]
pub struct DbExecuteRequest {
    /// One or more statements separated by `;`.
    pub sql: String,
    /// Required when a statement drops, truncates, or changes every row.
    pub confirm_destructive: Option<bool>,
    pub max_rows: Option<i64>,
    pub timeout_secs: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct DbStatementResult {
    pub index: usize,
    pub statement: String,
    /// `read` or `write`.
    pub kind: String,
    /// Command tag such as `UPDATE 3`.
    pub tag: Option<String>,
    pub affected_rows: Option<i64>,
    pub result: Option<QueryResult>,
}

#[derive(Serialize, ToSchema)]
pub struct DbExecuteResponse {
    /// All statements ran in one transaction (all applied or none).
    pub transactional: bool,
    pub statements: Vec<DbStatementResult>,
    pub elapsed_ms: u64,
}

#[derive(Deserialize, ToSchema)]
pub struct DbRedisRequest {
    /// Arguments, e.g. `["HGETALL", "user:1"]`. Preferred over `command`.
    pub args: Option<Vec<String>>,
    /// A command line as typed in redis-cli, e.g. `SET "a key" value EX 60`.
    pub command: Option<String>,
    /// Logical database, 0 to 15. Defaults to 0.
    pub db: Option<u8>,
    /// Required for FLUSHDB, FLUSHALL, SCRIPT FLUSH and FUNCTION FLUSH/DELETE.
    pub confirm_destructive: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub struct DbRedisResponse {
    pub command: String,
    /// `read` or `write`.
    pub kind: String,
    /// The reply as JSON (strings, numbers, arrays, maps, or null).
    #[schema(value_type = Object)]
    pub reply: Value,
    pub elapsed_ms: u64,
}

#[derive(Serialize, ToSchema)]
pub struct DbKey {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// Milliseconds to expiry; -1 without expiry.
    pub ttl_ms: i64,
    pub memory_bytes: i64,
}

#[derive(Serialize, ToSchema)]
pub struct DbKeyPage {
    /// Pass back as `cursor` for the next page; `0` means the scan is complete.
    pub cursor: String,
    pub keys: Vec<DbKey>,
}

#[derive(Serialize, ToSchema)]
pub struct DbKeyDetail {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub ttl_ms: i64,
    pub memory_bytes: Option<i64>,
    /// Elements (or bytes for strings) in the key.
    pub length: Option<i64>,
    /// String value (first 64 KiB), list/set items, `[field, value]` /
    /// `[member, score]` pairs, or `[id, [[field, value]]]` stream entries.
    #[schema(value_type = Object)]
    pub value: Value,
    pub truncated: bool,
}

#[derive(Serialize, ToSchema)]
pub struct DbSession {
    pub id: String,
    pub user_name: Option<String>,
    pub database: Option<String>,
    pub client: Option<String>,
    pub state: Option<String>,
    pub duration_secs: Option<i64>,
    pub waiting_on: Option<String>,
    pub query: Option<String>,
    pub blocked_by: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct DbCancelRequest {
    /// Close the whole session instead of cancelling its current statement.
    pub terminate: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub struct DbCancelResult {
    pub session: String,
    pub terminated: bool,
    /// The server accepted the request.
    pub ok: bool,
}

#[derive(Deserialize)]
struct DatabaseQuery {
    database: Option<String>,
}

#[derive(Deserialize, IntoParams)]
pub struct TableQuery {
    /// PostgreSQL logical database on the same instance. Omit to use the configured default.
    pub database: Option<String>,
    pub schema: Option<String>,
    pub name: String,
}

#[derive(Deserialize, IntoParams)]
pub struct RowsQuery {
    /// PostgreSQL logical database on the same instance. Omit to use the configured default.
    pub database: Option<String>,
    pub schema: Option<String>,
    pub name: String,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub order_by: Option<String>,
    /// `asc` or `desc`.
    pub order: Option<String>,
}

#[derive(Deserialize)]
pub struct KeysQuery {
    pub pattern: Option<String>,
    pub cursor: Option<String>,
    pub count: Option<u32>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub db: Option<u8>,
}

#[derive(Deserialize)]
pub struct KeyQuery {
    pub key: String,
    pub db: Option<u8>,
    pub limit: Option<u32>,
}

// --------------------------------------------------------------- settings

struct Settings {
    agent_access: AgentAccess,
    max_rows: i32,
    timeout_secs: i32,
    updated_at: Option<DateTime<Utc>>,
}

impl Settings {
    fn limits(&self) -> ConsoleLimits {
        ConsoleLimits {
            max_rows: self.max_rows as usize,
            timeout_secs: self.timeout_secs as u64,
        }
    }

    fn view(&self) -> DbConsoleSettings {
        DbConsoleSettings {
            agent_access: self.agent_access.as_str().into(),
            max_rows: self.max_rows,
            timeout_secs: self.timeout_secs,
            updated_at: self.updated_at,
        }
    }
}

async fn load_settings(
    state: &AppState,
    id: Uuid,
    compose: Option<&ComposeDatabase>,
) -> Result<Settings, ApiError> {
    if let Some(database) = compose {
        return Ok(Settings {
            agent_access: AgentAccess::parse(&database.agent_access).unwrap_or(AgentAccess::Off),
            max_rows: database.max_rows,
            timeout_secs: database.timeout_secs,
            updated_at: database.settings_updated_at,
        });
    }
    let row = sqlx::query!(
        r#"SELECT agent_access, max_rows, timeout_secs, updated_at
           FROM database_console_settings WHERE service_id = $1"#,
        id
    )
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    Ok(match row {
        Some(row) => Settings {
            agent_access: AgentAccess::parse(&row.agent_access).unwrap_or(AgentAccess::Read),
            max_rows: row.max_rows,
            timeout_secs: row.timeout_secs,
            updated_at: Some(row.updated_at),
        },
        None => Settings {
            agent_access: AgentAccess::Read,
            max_rows: console::DEFAULT_MAX_ROWS as i32,
            timeout_secs: console::DEFAULT_TIMEOUT_SECS as i32,
            updated_at: None,
        },
    })
}

async fn get_settings(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<DbConsoleSettings>, ApiError> {
    let compose = compose_databases::find(&state, id).await?;
    if compose.is_none() {
        load_database(&state, id).await?;
    }
    Ok(Json(
        load_settings(&state, id, compose.as_ref()).await?.view(),
    ))
}

async fn save_settings(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<SaveDbConsoleSettings>,
) -> Result<Json<DbConsoleSettings>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let compose = compose_databases::find(&state, id).await?;
    if compose.is_none() {
        load_database(&state, id).await?;
    }
    let current = load_settings(&state, id, compose.as_ref()).await?;
    let access = match body.agent_access.as_deref() {
        Some(value) => {
            AgentAccess::parse(value).map_err(|e| bad("invalid_access", e.to_string()))?
        }
        None => current.agent_access,
    };
    if auth.via_mcp && access > current.agent_access {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "agent_cannot_raise_access",
            format!(
                "Agents can lower database access but not raise it (current: {}). Ask a person to change it in the panel: service → Database → Agent access.",
                current.agent_access.as_str()
            ),
        ));
    }
    let max_rows = body.max_rows.unwrap_or(current.max_rows);
    if !(1..=console::MAX_ROWS_LIMIT as i32).contains(&max_rows) {
        return Err(bad(
            "invalid_max_rows",
            format!("max_rows must be 1 to {}.", console::MAX_ROWS_LIMIT),
        ));
    }
    let timeout_secs = body.timeout_secs.unwrap_or(current.timeout_secs);
    if !(1..=console::MAX_TIMEOUT_SECS as i32).contains(&timeout_secs) {
        return Err(bad(
            "invalid_timeout",
            format!("timeout_secs must be 1 to {}.", console::MAX_TIMEOUT_SECS),
        ));
    }
    if compose.is_some() {
        if access == AgentAccess::ReadWrite {
            return Err(compose_read_only());
        }
        let affected = sqlx::query(
            r#"
            UPDATE compose_databases
            SET agent_access = $2, max_rows = $3, timeout_secs = $4, settings_updated_at = now()
            WHERE id = $1 AND (NOT $5 OR agent_access = 'read' OR $2 = 'off')
            "#,
        )
        .bind(id)
        .bind(access.as_str())
        .bind(max_rows)
        .bind(timeout_secs)
        .bind(auth.via_mcp)
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?
        .rows_affected();
        if affected == 0 {
            return Err(conflict(
                "settings_changed",
                "The connection settings changed. Reload and try again.",
            ));
        }
    } else {
        sqlx::query!(
            r#"
        INSERT INTO database_console_settings (service_id, agent_access, max_rows, timeout_secs, updated_by)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (service_id) DO UPDATE
        SET agent_access = EXCLUDED.agent_access, max_rows = EXCLUDED.max_rows,
            timeout_secs = EXCLUDED.timeout_secs, updated_by = EXCLUDED.updated_by, updated_at = now()
        "#,
            id,
            access.as_str(),
            max_rows,
            timeout_secs,
            auth.id,
        )
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
    }
    audit::record(
        &state.pool,
        Some(auth.id),
        "database.console_settings",
        "service",
        Some(&id.to_string()),
        json!({
            "agent_access": access.as_str(),
            "previous_agent_access": current.agent_access.as_str(),
            "max_rows": max_rows,
            "timeout_secs": timeout_secs,
            "via_mcp": auth.via_mcp,
        }),
        None,
    )
    .await;
    let updated = if compose.is_some() {
        Some(compose_databases::find(&state, id).await?.ok_or_else(|| {
            conflict(
                "connection_removed",
                "The Compose database connection was removed",
            )
        })?)
    } else {
        None
    };
    Ok(Json(
        load_settings(&state, id, updated.as_ref()).await?.view(),
    ))
}

// ---------------------------------------------------------------- context

#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    /// Statistics without data.
    Meta,
    /// Schema, rows, read queries, sessions.
    Read,
    /// Changes.
    Write,
}

struct Connection {
    engine: Engine,
    version: String,
    database: String,
    username: String,
    password: String,
    root_password: Option<String>,
}

impl From<DatabaseInfo> for Connection {
    fn from(info: DatabaseInfo) -> Self {
        Self {
            engine: info.engine,
            version: info.version,
            database: info.database,
            username: info.username,
            password: info.password,
            root_password: info.root_password,
        }
    }
}

struct Console {
    info: Connection,
    loopback_port: Option<u16>,
    compose_owned: bool,
    settings: Settings,
    driver: Arc<dyn NodeDriver>,
    container: String,
}

async fn open(
    state: &AppState,
    auth: &AuthUser,
    id: Uuid,
    need: Need,
) -> Result<Console, ApiError> {
    let compose = compose_databases::find(state, id).await?;
    if compose.is_some() && need == Need::Write {
        return Err(compose_read_only());
    }
    let settings = load_settings(state, id, compose.as_ref()).await?;
    match need {
        Need::Write => {
            auth.require_write()?;
            if auth.via_mcp && settings.agent_access < AgentAccess::ReadWrite {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "agent_read_only",
                    format!(
                        "Agent access to this database is '{}', so changes are refused. A person can allow them in the panel: service → Database → Agent access → Read and write.",
                        settings.agent_access.as_str()
                    ),
                ));
            }
        }
        Need::Read => {
            if auth.via_mcp && settings.agent_access < AgentAccess::Read {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "agent_access_off",
                    "Agent access to this database is off. Statistics are still available from …/db/overview; a person can allow reads in the panel: service → Database → Agent access.",
                ));
            }
        }
        Need::Meta => {}
    }
    connect(state, id, compose, settings).await
}

fn compose_read_only() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "compose_database_read_only",
        "The Compose database console supports read-only operations",
    )
}

async fn connect(
    state: &AppState,
    id: Uuid,
    compose: Option<ComposeDatabase>,
    settings: Settings,
) -> Result<Console, ApiError> {
    if let Some(database) = compose {
        let stack = crate::stacks::load(state, database.stack_id).await?;
        let driver = driver_for(state, stack.server_id).await?;
        let container =
            compose_databases::resolve_container(driver.as_ref(), &stack, &database.service_name)
                .await?;
        let password = database.password(state)?;
        let engine =
            Engine::parse(&database.engine).map_err(|e| bad("invalid_engine", e.to_string()))?;
        return Ok(Console {
            info: Connection {
                engine,
                version: String::new(),
                database: database.database_name,
                username: database.username,
                password,
                root_password: None,
            },
            loopback_port: Some(
                u16::try_from(database.port)
                    .map_err(|_| bad("invalid_port", "Invalid database port."))?,
            ),
            compose_owned: true,
            settings,
            driver,
            container,
        });
    }
    let info = load_database(state, id).await?;
    let container = info.current_container_id.clone().ok_or_else(|| {
        conflict(
            "not_running",
            "The database has no container yet; start it first (POST …/start).",
        )
    })?;
    let driver = driver_for(state, info.server_id).await?;
    let port = info.adopted.then_some(info.port);
    Ok(Console {
        info: info.into(),
        loopback_port: port,
        compose_owned: false,
        settings,
        driver,
        container,
    })
}

pub(super) async fn verify_compose_login(
    driver: Arc<dyn NodeDriver>,
    container: String,
    login: ConsoleLogin,
    port: u16,
) -> Result<(), ApiError> {
    let target = compose_probe(driver, container, &login, port);
    let verified = match login.engine {
        Engine::Postgres | Engine::Mysql | Engine::Mariadb => {
            catalog(&target, &login, "SELECT 1 AS connected")
                .await
                .is_ok_and(|result| result.get(0, "connected") == Some("1"))
        }
        Engine::Redis => run(
            &target,
            console::redis_raw(&login.password, 0, &["PING"]),
            5,
            false,
        )
        .await
        .is_ok_and(|result| result.error.is_none() && result.stdout.trim() == "PONG"),
        Engine::Mongo => mongo_probe(
            &target,
            port,
            r#"print(JSON.stringify({ok: admin.runCommand({ping: 1}).ok}));"#,
        )
        .await
        .is_some_and(|value| value["ok"] == 1),
    };
    if !verified {
        // Client and driver output can include untrusted container data.
        return Err(bad(
            "runtime_connection_failed",
            "Could not connect with the container credentials. Check the database, username and port, or enter a password manually.",
        ));
    }
    Ok(())
}

fn compose_probe(
    driver: Arc<dyn NodeDriver>,
    container: String,
    login: &ConsoleLogin,
    port: u16,
) -> Console {
    Console {
        info: Connection {
            engine: login.engine,
            version: String::new(),
            database: login.database.clone(),
            username: login.username.clone(),
            password: login.password.clone(),
            root_password: None,
        },
        loopback_port: Some(port),
        compose_owned: true,
        settings: Settings {
            agent_access: AgentAccess::Off,
            max_rows: 1,
            timeout_secs: 5,
            updated_at: None,
        },
        driver,
        container,
    }
}

pub(super) async fn inspect_compose_storage(
    driver: Arc<dyn NodeDriver>,
    container: String,
    login: ConsoleLogin,
    port: u16,
) -> Result<(String, String), ApiError> {
    let target = compose_probe(driver, container, &login, port);
    let unavailable = || {
        conflict(
            "database_storage_unverified",
            "Could not verify the database storage. Check that the saved login can inspect the server settings.",
        )
    };
    let (directory, version) = match login.engine {
        Engine::Postgres | Engine::Mysql | Engine::Mariadb => {
            let sql = match login.engine {
                Engine::Postgres => "SELECT current_setting('data_directory') AS directory, current_setting('server_version') AS version",
                _ => "SELECT @@datadir AS directory, VERSION() AS version",
            };
            let row = catalog(&target, &login, sql)
                .await
                .map_err(|_| unavailable())?;
            (
                row.get(0, "directory").ok_or_else(unavailable)?.to_owned(),
                row.get(0, "version").ok_or_else(unavailable)?.to_owned(),
            )
        }
        Engine::Redis => {
            let call = |args: &[&str]| {
                run(
                    &target,
                    console::redis_raw(&login.password, 0, args),
                    5,
                    false,
                )
            };
            let (dir, info, saving) = tokio::join!(
                call(&["CONFIG", "GET", "dir"]),
                call(&["INFO"]),
                call(&["CONFIG", "GET", "save"]),
            );
            let output = |result: Result<RunOutput, ApiError>| {
                result
                    .ok()
                    .filter(|out| out.error.is_none() && !out.truncated)
                    .map(|out| out.stdout)
                    .ok_or_else(unavailable)
            };
            let dir = output(dir)?;
            let dir = dir
                .strip_prefix("dir\n")
                .ok_or_else(unavailable)?
                .trim_end_matches('\n');
            let info = console::redis_info(&output(info)?);
            let version = info
                .get("redis_version")
                .ok_or_else(unavailable)?
                .to_owned();
            let saving = output(saving)?;
            let snapshots = saving
                .strip_prefix("save\n")
                .ok_or_else(unavailable)?
                .trim();
            if info.get("aof_enabled").is_none_or(|value| value != "1") && snapshots.is_empty() {
                return Err(conflict(
                    "redis_persistence_disabled",
                    "Enable Redis snapshots or append-only persistence before extracting this database.",
                ));
            }
            (dir.to_owned(), version)
        }
        Engine::Mongo => {
            let result = mongo_probe(&target, port, r#"
const options = admin.runCommand({getCmdLineOpts: 1});
const info = admin.runCommand({buildInfo: 1});
if (!options.ok || !info.ok) quit(1);
print(JSON.stringify({directory: options.parsed.storage?.dbPath ?? "/data/db", version: info.version}));
"#).await.ok_or_else(unavailable)?;
            (
                result["directory"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .to_owned(),
                result["version"]
                    .as_str()
                    .ok_or_else(unavailable)?
                    .to_owned(),
            )
        }
    };
    if !directory.starts_with('/') || directory.contains(['\0', '\n', '\r']) {
        return Err(unavailable());
    }
    let resolved = target
        .driver
        .exec(
            &target.container,
            vec!["readlink".into(), "-f".into(), directory],
        )
        .await
        .map_err(|_| unavailable())?;
    let path = resolved.output.strip_suffix('\n').ok_or_else(unavailable)?;
    if resolved.exit_code != 0 || !path.starts_with('/') || path.contains(['\0', '\n', '\r']) {
        return Err(unavailable());
    }
    Ok((path.to_owned(), version))
}

async fn mongo_probe(target: &Console, port: u16, check: &str) -> Option<Value> {
    const CONNECT: &str = r#"
const login = encodeURIComponent(process.env.DYMINI_DB_USER);
const pass = encodeURIComponent(process.env.DYMINI_DB_PASSWORD);
const auth = pass ? login + ":" + pass + "@" : "";
const admin = new Mongo("mongodb://" + auth + "127.0.0.1:" + process.env.DYMINI_DB_PORT + "/?authSource=admin&serverSelectionTimeoutMS=5000").getDB("admin");
"#;
    let command = ToolCommand {
        argv: vec![
            "mongosh".into(),
            "--nodb".into(),
            "--norc".into(),
            "--quiet".into(),
            "--eval".into(),
            format!("{CONNECT}\n{check}"),
        ],
        env: vec![
            ("DYMINI_DB_USER".into(), target.info.username.clone()),
            ("DYMINI_DB_PASSWORD".into(), target.info.password.clone()),
            ("DYMINI_DB_PORT".into(), port.to_string()),
            ("DYMINI_DB_NAME".into(), target.info.database.clone()),
        ],
    };
    let output = run(target, command, 5, false).await.ok()?;
    if output.error.is_some() || output.truncated {
        return None;
    }
    serde_json::from_str(output.stdout.trim()).ok()
}

impl Console {
    /// Select a logical database for this request using the same login and container.
    fn select_database(&mut self, database: Option<String>) -> Result<bool, ApiError> {
        let Some(database) = database else {
            return Ok(false);
        };
        if self.info.engine != Engine::Postgres {
            return Err(bad(
                "engine_mismatch",
                "Database selection is available for PostgreSQL.",
            ));
        }
        if database.is_empty() || database.len() > 63 || database.contains('\0') {
            return Err(bad(
                "invalid_database",
                "Database names must be 1 to 63 bytes without NUL.",
            ));
        }
        let changed = self.info.database != database;
        self.info.database = database;
        Ok(changed)
    }

    fn login(&self) -> ConsoleLogin {
        ConsoleLogin {
            engine: self.info.engine,
            database: self.info.database.clone(),
            username: self.info.username.clone(),
            password: self.info.password.clone(),
        }
    }

    /// MySQL/MariaDB root for server-wide statistics and sessions; the app
    /// login elsewhere.
    fn admin_login(&self) -> ConsoleLogin {
        match &self.info.root_password {
            Some(root) if matches!(self.info.engine, Engine::Mysql | Engine::Mariadb) => {
                ConsoleLogin {
                    engine: self.info.engine,
                    database: self.info.database.clone(),
                    username: "root".into(),
                    password: root.clone(),
                }
            }
            _ => self.login(),
        }
    }

    fn dialect(&self) -> Result<SqlDialect, ApiError> {
        console::dialect(self.info.engine).map_err(|e| bad("engine_mismatch", e.to_string()))
    }

    fn require_redis(&self) -> Result<(), ApiError> {
        if self.info.engine == Engine::Redis {
            Ok(())
        } else {
            Err(bad(
                "engine_mismatch",
                format!(
                    "This is a {} database; use the SQL endpoints (…/db/query, …/db/execute).",
                    self.info.engine.as_str()
                ),
            ))
        }
    }

    /// Request limits, bounded by the database's settings.
    fn limits(
        &self,
        max_rows: Option<i64>,
        timeout_secs: Option<i64>,
    ) -> Result<ConsoleLimits, ApiError> {
        let ceiling = self.settings.limits();
        let limits = ConsoleLimits::new(max_rows, timeout_secs, ceiling)
            .map_err(|e| bad("invalid_limits", e.to_string()))?;
        if limits.max_rows > ceiling.max_rows || limits.timeout_secs > ceiling.timeout_secs {
            return Err(bad(
                "limit_exceeded",
                format!(
                    "This database allows at most {} rows and {} seconds per query; raise them in the console settings.",
                    ceiling.max_rows, ceiling.timeout_secs
                ),
            ));
        }
        Ok(limits)
    }

    fn catalog_limits(&self) -> ConsoleLimits {
        ConsoleLimits {
            max_rows: CATALOG_ROWS,
            timeout_secs: 20,
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut secrets = vec![self.info.password.as_str()];
        secrets.extend(self.info.root_password.as_deref());
        dymini_panel_core::redact(text, &secrets)
    }
}

struct RunOutput {
    stdout: String,
    /// Client error text when it exited non-zero.
    error: Option<String>,
    truncated: bool,
}

/// Run a client command and collect stdout. `drain` keeps reading past the
/// cap so a write script is never cut short.
async fn run(
    console: &Console,
    mut tool: ToolCommand,
    timeout_secs: u64,
    drain: bool,
) -> Result<RunOutput, ApiError> {
    if let Some(port) = console.loopback_port {
        dymini_panel_core::configure_database_loopback(
            &mut tool,
            console.info.engine,
            port,
            &console.info.username,
        );
    }
    let spec = ExecSpec {
        command: tool.argv,
        env: tool.env,
        user: None,
    };
    let collect = async {
        let mut stream = console
            .driver
            .exec_read(&console.container, spec)
            .await
            .map_err(|error| node_error(console, &error.to_string()))?;
        let mut buffer = Vec::new();
        let mut truncated = false;
        let mut error = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(bytes) => {
                    if buffer.len() + bytes.len() > OUTPUT_CAP {
                        truncated = true;
                        if !drain {
                            break;
                        }
                    } else {
                        buffer.extend_from_slice(&bytes);
                    }
                }
                Err(failure) => {
                    error = Some(failure.to_string());
                    break;
                }
            }
        }
        Ok::<_, ApiError>(RunOutput {
            stdout: String::from_utf8_lossy(&buffer).into_owned(),
            error,
            truncated,
        })
    };
    match tokio::time::timeout(Duration::from_secs(timeout_secs + 15), collect).await {
        Ok(result) => result,
        Err(_) => Err(ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "query_timeout",
            format!("No answer within {timeout_secs} seconds. Narrow the query, add an index, or raise timeout_secs."),
        )),
    }
}

fn node_error(console: &Console, message: &str) -> ApiError {
    let message = console.redact(message);
    if message.contains("is not running") || message.contains("No such container") {
        return conflict(
            "not_running",
            if console.compose_owned {
                "Start the Compose stack to use this database"
            } else {
                "The database container is not running; start it first (POST …/start)."
            },
        );
    }
    ApiError::new(StatusCode::BAD_GATEWAY, "node", message)
}

/// The client's own error text from a driver error.
fn client_error(console: &Console, message: &str) -> ApiError {
    if message.contains("is not available in the container") {
        return ApiError::new(
            StatusCode::BAD_GATEWAY,
            "client_missing",
            "The database image has no command-line client; the console needs the official image.",
        );
    }
    if message.contains("is not running") || message.contains("No such container") {
        return node_error(console, message);
    }
    let detail = message
        .find(" exited with code ")
        .and_then(|at| {
            message[at..]
                .find(": ")
                .map(|colon| &message[at + colon + 2..])
        })
        .unwrap_or(message);
    let text = match console.info.engine {
        Engine::Postgres => console::psql_error(detail),
        Engine::Mysql | Engine::Mariadb => console::mysql_error(detail),
        _ => detail.trim().to_owned(),
    };
    let text = console.redact(&text);
    let text = if text.is_empty() {
        "The database client failed without a message.".to_owned()
    } else {
        text
    };
    if text.contains("statement timeout")
        || text.contains("max_statement_time")
        || text.contains("maximum statement execution time")
    {
        return ApiError::new(StatusCode::GATEWAY_TIMEOUT, "query_timeout", text);
    }
    bad("query_failed", text)
}

fn statement_error(error: dymini_panel_core::Error) -> ApiError {
    bad("invalid_sql", error.to_string())
}

fn elapsed(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

/// Run one checked read statement and return its rows.
async fn read_statement(
    console: &Console,
    login: &ConsoleLogin,
    statement: &SqlStatement,
    limits: ConsoleLimits,
) -> Result<QueryResult, ApiError> {
    let dialect = console.dialect()?;
    let tool = match dialect {
        SqlDialect::Postgres => console::pg_read_command(login, statement, limits),
        SqlDialect::Mysql => console::mysql_read_command(login, statement, limits, &nonce())
            .map_err(statement_error)?,
    };
    let output = run(console, tool, limits.timeout_secs, false).await?;
    if let Some(error) = output.error {
        return Err(client_error(console, &error));
    }
    let mut result = match dialect {
        SqlDialect::Postgres => console::psql_table(&output.stdout, limits.max_rows),
        SqlDialect::Mysql => console::mysql_xml(&output.stdout, limits.max_rows)
            .pop()
            .unwrap_or_default(),
    };
    if output.truncated {
        result.rows.pop();
        result.truncated = true;
    }
    Ok(result)
}

/// Run trusted catalog SQL (our own constants) through the same checks.
async fn catalog(
    console: &Console,
    login: &ConsoleLogin,
    sql: &str,
) -> Result<QueryResult, ApiError> {
    let dialect = console.dialect()?;
    let statements = console::split_sql(sql, dialect).map_err(statement_error)?;
    read_statement(console, login, &statements[0], console.catalog_limits()).await
}

fn nonce() -> String {
    hex::encode(dymini_panel_core::random_bytes::<6>())
}

fn parse_i64(value: Option<&str>) -> Option<i64> {
    value
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v as i64)
}

fn truthy(value: Option<&str>) -> bool {
    matches!(value, Some("t" | "true" | "1" | "YES" | "yes"))
}

// --------------------------------------------------------------- overview

async fn overview(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<DatabaseQuery>,
) -> Result<Json<DbOverview>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Meta).await?;
    let alternate = console.select_database(query.database)?;
    let (server_version, stats) = collect_stats(&console).await?;
    Ok(Json(DbOverview {
        engine: console.info.engine.as_str().into(),
        version: console.info.version.clone(),
        server_version,
        stats,
        chart_metrics: if alternate {
            Vec::new()
        } else {
            crate::monitor::databases::metrics_for(console.info.engine)
                .into_iter()
                .map(str::to_owned)
                .collect()
        },
        agent_access: console.settings.agent_access.as_str().into(),
        checked_at: Utc::now(),
    }))
}

async fn databases(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<DbDatabaseList>, ApiError> {
    let console = open(&state, &auth, id, Need::Read).await?;
    if console.info.engine != Engine::Postgres {
        return Err(bad(
            "engine_mismatch",
            "Database discovery is available for PostgreSQL.",
        ));
    }
    let result = catalog(&console, &console.login(), console::PG_DATABASES_SQL).await?;
    let databases = result
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, _)| {
            Some(DbLogicalDatabase {
                name: result.get(index, "name")?.to_owned(),
                size_bytes: result
                    .get(index, "size_bytes")
                    .and_then(|size| size.parse().ok()),
            })
        })
        .collect();
    Ok(Json(DbDatabaseList {
        default_database: console.info.database,
        databases,
    }))
}

/// Server version and overview numbers. Also used by the metrics sampler.
async fn collect_stats(console: &Console) -> Result<(Option<String>, Vec<DbStat>), ApiError> {
    match console.info.engine {
        Engine::Postgres => {
            let row = catalog(console, &console.login(), console::PG_OVERVIEW_SQL).await?;
            Ok((
                row.get(0, "server_version").map(str::to_owned),
                console::pg_overview_stats(&row),
            ))
        }
        Engine::Mysql | Engine::Mariadb => {
            let (status, variables, size) = mysql_overview(console).await?;
            let version = variables.get("version").cloned();
            Ok((
                version,
                console::mysql_overview_stats(&status, &variables, &size),
            ))
        }
        Engine::Redis => {
            let info = redis_info(console).await?;
            Ok((
                info.get("redis_version").cloned(),
                console::redis_overview_stats(&info),
            ))
        }
        Engine::Mongo => mongo_overview(console).await,
    }
}

async fn mongo_overview(console: &Console) -> Result<(Option<String>, Vec<DbStat>), ApiError> {
    let port = console
        .loopback_port
        .unwrap_or_else(|| Engine::Mongo.port());
    let values = mongo_probe(
        console,
        port,
        r#"
const status = admin.runCommand({serverStatus: 1});
if (!status.ok) quit(1);
const stats = admin.getSiblingDB(process.env.DYMINI_DB_NAME).runCommand({dbStats: 1});
print(JSON.stringify({
  version: status.version,
  connections: Number(status.connections?.current),
  active_connections: Number(status.connections?.active),
  max_connections: Number(status.connections?.current) + Number(status.connections?.available),
  uptime_secs: Number(status.uptime),
  used_memory: Number(status.mem?.resident) * 1024 * 1024,
  size_bytes: stats.ok ? Number(stats.storageSize) + Number(stats.indexSize) : null,
  queries: Object.values(status.opcounters ?? {}).reduce((total, value) => total + Number(value), 0)
}));
"#,
    )
    .await
    .ok_or_else(|| {
        bad(
            "mongo_health_unavailable",
            "Could not read MongoDB health. Check that the saved login can run serverStatus.",
        )
    })?;
    let version = values["version"].as_str().map(str::to_owned);
    let stats = [
        ("connections", "Connections", "count"),
        ("active_connections", "Active connections", "count"),
        ("max_connections", "Connection limit", "count"),
        ("uptime_secs", "Uptime", "seconds"),
        ("used_memory", "Memory used", "bytes"),
        ("size_bytes", "Database size", "bytes"),
        ("queries", "Operations processed", "count"),
    ]
    .into_iter()
    .filter_map(|(key, label, unit)| {
        Some(DbStat {
            key: key.into(),
            label: label.into(),
            unit: unit.into(),
            value: values[key].as_f64()?,
        })
    })
    .collect();
    Ok((version, stats))
}

type MysqlOverview = (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    QueryResult,
);

async fn mysql_overview(console: &Console) -> Result<MysqlOverview, ApiError> {
    let admin = console.admin_login();
    let (status, variables, size) = tokio::join!(
        catalog(console, &admin, console::MYSQL_STATUS_SQL),
        catalog(console, &admin, console::MYSQL_VARIABLES_SQL),
        catalog(console, &admin, console::MYSQL_SIZE_SQL),
    );
    let lower =
        |result: QueryResult| -> std::collections::BTreeMap<String, String> { result.pairs() };
    Ok((lower(status?), lower(variables?), size?))
}

async fn redis_info(
    console: &Console,
) -> Result<std::collections::BTreeMap<String, String>, ApiError> {
    let output = run(
        console,
        console::redis_raw(&console.info.password, 0, &["INFO", "everything"]),
        15,
        false,
    )
    .await?;
    if let Some(error) = output.error {
        return Err(client_error(console, &error));
    }
    if output.stdout.trim_start().starts_with("ERR") || output.stdout.contains("NOAUTH") {
        return Err(bad("query_failed", console.redact(output.stdout.trim())));
    }
    let mut info = console::redis_info(&output.stdout);
    let config = run(
        console,
        console::redis_raw(&console.info.password, 0, &["CONFIG", "GET", "maxclients"]),
        15,
        false,
    )
    .await?;
    let lines: Vec<&str> = config.stdout.lines().collect();
    if lines.len() >= 2 {
        info.insert("maxclients".into(), lines[1].trim().to_owned());
    }
    Ok(info)
}

// --------------------------------------------------------------- insights

async fn insights(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<DatabaseQuery>,
) -> Result<Json<DbInsights>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Read).await?;
    console.select_database(query.database)?;
    let mut findings = Vec::new();
    let mut skipped = Vec::new();
    let mut slow_queries = None;
    match console.info.engine {
        Engine::Postgres => {
            let login = console.login();
            let row = catalog(&console, &login, console::PG_OVERVIEW_SQL).await?;
            findings.extend(console::pg_overview_findings(&row));
            let checks = futures_util::future::join_all(
                console::PG_CHECKS
                    .iter()
                    .map(|(name, sql)| async { (*name, catalog(&console, &login, sql).await) }),
            )
            .await;
            for (name, result) in checks {
                match result {
                    Ok(result) => findings.extend(console::pg_check_findings(name, &result)),
                    Err(error) => skipped.push(format!("{name}: {}", error.public_message())),
                }
            }
            if row.get(0, "stat_statements") == Some("t") {
                match catalog(&console, &login, console::PG_SLOW_QUERIES_SQL).await {
                    Ok(result) => slow_queries = Some(result),
                    Err(error) => skipped.push(format!("slow_queries: {}", error.public_message())),
                }
            }
        }
        Engine::Mysql | Engine::Mariadb => {
            let admin = console.admin_login();
            let (status, variables, _) = mysql_overview(&console).await?;
            findings.extend(console::mysql_overview_findings(&status, &variables));
            let uptime = status
                .get("Uptime")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
            let checks = futures_util::future::join_all(
                console::MYSQL_CHECKS
                    .iter()
                    .map(|(name, sql)| async { (*name, catalog(&console, &admin, sql).await) }),
            )
            .await;
            for (name, result) in checks {
                match result {
                    Ok(result) => {
                        findings.extend(console::mysql_check_findings(name, &result, uptime))
                    }
                    Err(error) => skipped.push(format!("{name}: {}", error.public_message())),
                }
            }
            if variables
                .get("performance_schema")
                .is_some_and(|v| v.eq_ignore_ascii_case("ON"))
            {
                match catalog(&console, &admin, console::MYSQL_SLOW_QUERIES_SQL).await {
                    Ok(result) => {
                        findings.extend(console::mysql_slow_query_findings(&result));
                        slow_queries = Some(result);
                    }
                    Err(error) => skipped.push(format!("slow_queries: {}", error.public_message())),
                }
            }
        }
        Engine::Redis => {
            let info = redis_info(&console).await?;
            let slowlog = redis_slowlog(&console).await;
            let length = slowlog.as_ref().map(|r| r.rows.len()).unwrap_or(0);
            findings.extend(console::redis_findings(&info, length));
            match slowlog {
                Ok(result) => slow_queries = Some(result),
                Err(error) => skipped.push(format!("slowlog: {}", error.public_message())),
            }
        }
        Engine::Mongo => {}
    }
    console::sort_findings(&mut findings);
    Ok(Json(DbInsights {
        engine: console.info.engine.as_str().into(),
        findings,
        slow_queries,
        skipped,
        checked_at: Utc::now(),
    }))
}

async fn redis_json(console: &Console, db: u8, args: Vec<String>) -> Result<Value, ApiError> {
    let command = console::check_redis(args).map_err(statement_error)?;
    let output = run(
        console,
        console::redis_command(&console.info.password, db, &command),
        15,
        false,
    )
    .await?;
    if let Some(error) = output.error {
        return Err(client_error(console, &error));
    }
    console::redis_reply(&output.stdout)
        .map_err(|message| bad("query_failed", console.redact(&message)))
}

async fn redis_slowlog(console: &Console) -> Result<QueryResult, ApiError> {
    let reply = redis_json(
        console,
        0,
        vec!["SLOWLOG".into(), "GET".into(), "25".into()],
    )
    .await?;
    let mut result = QueryResult {
        columns: ["id", "at", "duration_us", "command", "client"]
            .map(String::from)
            .to_vec(),
        ..QueryResult::default()
    };
    for entry in reply.as_array().into_iter().flatten() {
        let Some(fields) = entry.as_array() else {
            continue;
        };
        let text = |index: usize| {
            fields.get(index).map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
        };
        let command = fields.get(3).and_then(Value::as_array).map(|args| {
            args.iter()
                .take(6)
                .map(|a| {
                    a.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| a.to_string())
                })
                .collect::<Vec<_>>()
                .join(" ")
        });
        let at = text(1)
            .and_then(|t| t.parse::<i64>().ok())
            .and_then(|secs| DateTime::from_timestamp(secs, 0))
            .map(|t| t.to_rfc3339());
        result
            .rows
            .push(vec![text(0), at, text(2), command, text(4)]);
    }
    Ok(result)
}

// ----------------------------------------------------------------- schema

async fn tables(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<DatabaseQuery>,
) -> Result<Json<Vec<DbTable>>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Read).await?;
    console.select_database(query.database)?;
    let sql = match console.dialect()? {
        SqlDialect::Postgres => console::PG_TABLES_SQL,
        SqlDialect::Mysql => console::MYSQL_TABLES_SQL,
    };
    let result = catalog(&console, &console.login(), sql).await?;
    Ok(Json(
        result
            .records()
            .into_iter()
            .map(|row| {
                let text = |name: &str| row.get(name).copied().flatten();
                DbTable {
                    schema: text("schema").unwrap_or_default().to_owned(),
                    name: text("name").unwrap_or_default().to_owned(),
                    kind: text("kind").unwrap_or("table").to_owned(),
                    rows_estimate: parse_i64(text("rows_estimate")),
                    total_bytes: parse_i64(text("total_bytes")),
                    index_bytes: parse_i64(text("index_bytes")),
                }
            })
            .collect(),
    ))
}

fn default_schema(dialect: SqlDialect, info: &Connection, schema: Option<String>) -> String {
    schema
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| match dialect {
            SqlDialect::Postgres => "public".into(),
            SqlDialect::Mysql => info.database.clone(),
        })
}

async fn table(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<TableQuery>,
) -> Result<Json<DbTableDetail>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Read).await?;
    console.select_database(query.database)?;
    let dialect = console.dialect()?;
    let schema = default_schema(dialect, &console.info, query.schema);
    console::quote_ident(&query.name, dialect).map_err(statement_error)?;
    console::quote_ident(&schema, dialect).map_err(statement_error)?;
    if dialect == SqlDialect::Mysql && schema != console.info.database {
        return Err(bad(
            "invalid_schema",
            "Only tables of this service's database can be browsed.",
        ));
    }
    let table_literal = console::quote_literal(&query.name, dialect);
    let schema_literal = console::quote_literal(&schema, dialect);
    let (columns_sql, indexes_sql) = match dialect {
        SqlDialect::Postgres => (console::PG_COLUMNS_SQL, console::PG_INDEXES_SQL),
        SqlDialect::Mysql => (console::MYSQL_COLUMNS_SQL, console::MYSQL_INDEXES_SQL),
    };
    let fill = |sql: &str| {
        sql.replace("$SCHEMA", &schema_literal)
            .replace("$TABLE", &table_literal)
    };
    let login = console.login();
    let (columns_sql, indexes_sql) = (fill(columns_sql), fill(indexes_sql));
    let (columns, indexes) = tokio::join!(
        catalog(&console, &login, &columns_sql),
        catalog(&console, &login, &indexes_sql),
    );
    let columns = columns?;
    if columns.rows.is_empty() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Table {schema}.{} was not found.", query.name),
        ));
    }
    let indexes = indexes?;
    Ok(Json(DbTableDetail {
        schema,
        name: query.name,
        columns: columns
            .records()
            .into_iter()
            .map(|row| {
                let text = |name: &str| row.get(name).copied().flatten();
                DbColumn {
                    name: text("name").unwrap_or_default().into(),
                    data_type: text("data_type").unwrap_or_default().into(),
                    nullable: truthy(text("nullable")),
                    default_value: text("default_value").map(str::to_owned),
                    comment: text("comment").filter(|c| !c.is_empty()).map(str::to_owned),
                }
            })
            .collect(),
        indexes: indexes
            .records()
            .into_iter()
            .map(|row| {
                let text = |name: &str| row.get(name).copied().flatten();
                DbIndex {
                    name: text("name").unwrap_or_default().into(),
                    definition: text("definition").unwrap_or_default().into(),
                    is_unique: truthy(text("is_unique")),
                    is_primary: truthy(text("is_primary")),
                    is_valid: text("is_valid").is_none_or(|v| truthy(Some(v))),
                    size_bytes: parse_i64(text("size_bytes")),
                    scans: parse_i64(text("scans")),
                }
            })
            .collect(),
    }))
}

async fn rows(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<RowsQuery>,
) -> Result<Json<DbQueryResponse>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Read).await?;
    console.select_database(query.database)?;
    let dialect = console.dialect()?;
    let schema = default_schema(dialect, &console.info, query.schema);
    let limit = query.limit.unwrap_or(100);
    let limits = console.limits(Some(limit), None)?;
    let offset = query.offset.unwrap_or(0);
    if !(0..=10_000_000).contains(&offset) {
        return Err(bad("invalid_offset", "offset must be 0 to 10000000."));
    }
    let table = format!(
        "{}.{}",
        console::quote_ident(&schema, dialect).map_err(statement_error)?,
        console::quote_ident(&query.name, dialect).map_err(statement_error)?
    );
    let order = match query.order.as_deref() {
        None | Some("asc") => "ASC",
        Some("desc") => "DESC",
        Some(_) => return Err(bad("invalid_order", "order must be asc or desc.")),
    };
    let order_by = match &query.order_by {
        Some(column) => format!(
            " ORDER BY {} {order}",
            console::quote_ident(column, dialect).map_err(statement_error)?
        ),
        None => String::new(),
    };
    let sql = format!(
        "SELECT * FROM {table}{order_by} LIMIT {} OFFSET {offset}",
        limits.max_rows + 1
    );
    let statements = console::split_sql(&sql, dialect).map_err(statement_error)?;
    let started = Instant::now();
    let result = read_statement(&console, &console.login(), &statements[0], limits).await?;
    Ok(Json(DbQueryResponse {
        statement: statements[0].preview.clone(),
        result,
        elapsed_ms: elapsed(started),
    }))
}

// ---------------------------------------------------------------- queries

fn single_read(sql: &str, dialect: SqlDialect) -> Result<SqlStatement, ApiError> {
    let mut statements = console::split_sql(sql, dialect).map_err(statement_error)?;
    if statements.len() != 1 {
        return Err(bad(
            "single_statement",
            format!(
                "Send exactly one statement here (got {}); run scripts with POST …/db/execute.",
                statements.len()
            ),
        ));
    }
    let statement = statements.remove(0);
    if statement.kind(dialect) == StatementKind::Write {
        return Err(bad(
            "write_statement",
            format!(
                "{} changes data or settings, so it cannot run as a read. Use POST …/db/execute, which needs write access.",
                statement.first_word()
            ),
        ));
    }
    if let Some(reason) = statement.read_denied(dialect) {
        return Err(bad("read_denied", reason));
    }
    Ok(statement)
}

async fn query(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<DatabaseQuery>,
    Json(body): Json<DbQueryRequest>,
) -> Result<Json<DbQueryResponse>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Read).await?;
    console.select_database(query.database)?;
    let dialect = console.dialect()?;
    let statement = single_read(&body.sql, dialect)?;
    let limits = console.limits(body.max_rows, body.timeout_secs)?;
    let started = Instant::now();
    let result = read_statement(&console, &console.login(), &statement, limits).await?;
    Ok(Json(DbQueryResponse {
        statement: statement.preview,
        result,
        elapsed_ms: elapsed(started),
    }))
}

async fn explain(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<DatabaseQuery>,
    Json(body): Json<DbExplainRequest>,
) -> Result<Json<DbQueryResponse>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Read).await?;
    console.select_database(query.database)?;
    let dialect = console.dialect()?;
    let mut statements = console::split_sql(&body.sql, dialect).map_err(statement_error)?;
    if statements.len() != 1 {
        return Err(bad("single_statement", "Explain one statement at a time."));
    }
    let statement = statements.remove(0);
    if statement.first_word() == "EXPLAIN" {
        return Err(bad(
            "invalid_sql",
            "Send the statement without EXPLAIN; set analyze to measure it.",
        ));
    }
    let analyze = body.analyze.unwrap_or(false);
    if analyze && statement.kind(dialect) == StatementKind::Write {
        return Err(bad("write_statement", "analyze runs the statement, so it is only allowed for reads. Explain without analyze to see the plan of a write."));
    }
    let prefix = match (console.info.engine, analyze) {
        (Engine::Postgres, false) => "EXPLAIN (FORMAT TEXT)",
        (Engine::Postgres, true) => "EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)",
        (Engine::Mysql, false) => "EXPLAIN FORMAT=TREE",
        (Engine::Mysql, true) => "EXPLAIN ANALYZE",
        (Engine::Mariadb, false) => "EXPLAIN",
        (_, _) => "ANALYZE",
    };
    let wrapped = console::split_sql(&format!("{prefix} {}", statement.text), dialect)
        .map_err(statement_error)?;
    let started = Instant::now();
    let result = read_statement(
        &console,
        &console.login(),
        &wrapped[0],
        console.catalog_limits(),
    )
    .await?;
    Ok(Json(DbQueryResponse {
        statement: wrapped[0].preview.clone(),
        result,
        elapsed_ms: elapsed(started),
    }))
}

fn confirm_or_explain(
    destructive: &[(usize, &'static str)],
    confirmed: bool,
) -> Result<(), ApiError> {
    if destructive.is_empty() || confirmed {
        return Ok(());
    }
    let list = destructive
        .iter()
        .map(|(index, reason)| format!("Statement {}: {reason}", index + 1))
        .collect::<Vec<_>>()
        .join("; ");
    Err(ApiError::new(
        StatusCode::CONFLICT,
        "confirmation_required",
        format!("Nothing was run. {list}. Check that this is intended (take a backup first if the data matters), then send the same request with confirm_destructive: true."),
    ))
}

async fn execute(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<DatabaseQuery>,
    Json(body): Json<DbExecuteRequest>,
) -> Result<Json<DbExecuteResponse>, ApiError> {
    let mut console = open(&state, &auth, id, Need::Write).await?;
    console.select_database(query.database)?;
    let dialect = console.dialect()?;
    let statements = console::split_sql(&body.sql, dialect).map_err(statement_error)?;
    confirm_or_explain(
        &console::destructive_statements(&statements),
        body.confirm_destructive.unwrap_or(false),
    )?;
    let limits = console.limits(body.max_rows, body.timeout_secs)?;
    let plan = console::write_plan(&statements, dialect);
    let token = nonce();
    let login = console.login();
    let tool = match dialect {
        SqlDialect::Postgres => {
            console::pg_write_command(&login, &statements, plan, limits, &token)
        }
        SqlDialect::Mysql => {
            console::mysql_write_command(&login, &statements, plan, limits, &token)
                .map_err(statement_error)?
        }
    };
    let started = Instant::now();
    let script_timeout = limits
        .timeout_secs
        .saturating_mul(statements.len() as u64)
        .min(console::MAX_TIMEOUT_SECS * 4);
    let output = run(&console, tool, script_timeout, true).await?;
    let mut results = Vec::new();
    match dialect {
        SqlDialect::Postgres => {
            let parts = console::split_marked(&output.stdout, &token);
            for (index, part) in parts.iter().skip(1).enumerate().take(statements.len()) {
                let statement = &statements[index];
                let kind = statement.kind(dialect);
                let parsed =
                    console::psql_segment(part, kind == StatementKind::Read, limits.max_rows);
                let affected = parsed
                    .tag
                    .as_deref()
                    .and_then(|tag| tag.rsplit(' ').next())
                    .and_then(|n| n.parse::<i64>().ok())
                    .filter(|_| {
                        parsed.tag.as_deref().is_some_and(|t| {
                            t.starts_with("INSERT")
                                || t.starts_with("UPDATE")
                                || t.starts_with("DELETE")
                                || t.starts_with("MERGE")
                                || t.starts_with("COPY")
                        })
                    });
                results.push(DbStatementResult {
                    index,
                    statement: statement.preview.clone(),
                    kind: kind.as_str().into(),
                    tag: parsed.tag,
                    affected_rows: affected,
                    result: parsed.result,
                });
            }
        }
        SqlDialect::Mysql => {
            let sets = console::mysql_xml(&output.stdout, limits.max_rows);
            for (index, (result, affected)) in console::mysql_split_results(sets, &token)
                .into_iter()
                .enumerate()
                .take(statements.len())
            {
                let statement = &statements[index];
                results.push(DbStatementResult {
                    index,
                    statement: statement.preview.clone(),
                    kind: statement.kind(dialect).as_str().into(),
                    tag: affected.map(|n| format!("{} rows affected", n)),
                    affected_rows: affected,
                    result,
                });
            }
        }
    }
    let completed = results.len();
    audit::record(
        &state.pool,
        Some(auth.id),
        "database.execute",
        "service",
        Some(&id.to_string()),
        json!({
            "database": console.info.database,
            "statements": statements.iter().map(|s| s.preview.clone()).collect::<Vec<_>>(),
            "completed": completed,
            "transactional": plan.transactional,
            "failed": output.error.is_some(),
            "via_mcp": auth.via_mcp,
        }),
        None,
    )
    .await;
    if let Some(error) = output.error {
        let cause = client_error(&console, &error).public_message();
        let applied = if plan.transactional {
            "The transaction was rolled back; nothing was applied.".to_owned()
        } else if completed == 0 {
            "Nothing was applied.".to_owned()
        } else {
            format!("Statements 1 to {completed} were applied before the error; they ran without a transaction.")
        };
        let which = if completed >= statements.len() {
            "The commit failed".to_owned()
        } else {
            format!("Statement {} of {} failed", completed + 1, statements.len())
        };
        return Err(bad(
            "statement_failed",
            format!("{which}: {cause} {applied}"),
        ));
    }
    Ok(Json(DbExecuteResponse {
        transactional: plan.transactional,
        statements: results,
        elapsed_ms: elapsed(started),
    }))
}

// ------------------------------------------------------------------ redis

fn redis_args(body: &DbRedisRequest) -> Result<Vec<String>, ApiError> {
    match (&body.args, &body.command) {
        (Some(args), None) => Ok(args.clone()),
        (None, Some(line)) => console::parse_redis_line(line).map_err(statement_error),
        (Some(_), Some(_)) => Err(bad(
            "invalid_command",
            "Send either args or command, not both.",
        )),
        (None, None) => Err(bad(
            "invalid_command",
            "Send args, for example [\"GET\", \"key\"], or a command line.",
        )),
    }
}

fn redis_db(db: Option<u8>) -> Result<u8, ApiError> {
    match db.unwrap_or(0) {
        db @ 0..=15 => Ok(db),
        _ => Err(bad("invalid_db", "db must be 0 to 15.")),
    }
}

async fn redis_run(
    state: &AppState,
    auth: &AuthUser,
    id: Uuid,
    body: DbRedisRequest,
    write: bool,
) -> Result<Json<DbRedisResponse>, ApiError> {
    let console = open(
        state,
        auth,
        id,
        if write { Need::Write } else { Need::Read },
    )
    .await?;
    console.require_redis()?;
    let db = redis_db(body.db)?;
    let command = console::check_redis(redis_args(&body)?).map_err(statement_error)?;
    if !write && command.kind == StatementKind::Write {
        return Err(bad(
            "write_statement",
            format!("{} changes data or settings; use POST …/db/redis/execute, which needs write access.", command.name),
        ));
    }
    if let Some(reason) = command.destructive {
        confirm_or_explain(&[(0, reason)], body.confirm_destructive.unwrap_or(false))?;
    }
    let timeout = console.settings.timeout_secs as u64;
    let started = Instant::now();
    let output = run(
        &console,
        console::redis_command(&console.info.password, db, &command),
        timeout,
        false,
    )
    .await?;
    if let Some(error) = output.error {
        return Err(client_error(&console, &error));
    }
    let reply = console::redis_reply(&output.stdout)
        .map_err(|message| bad("query_failed", console.redact(&message)));
    if write {
        audit::record(
            &state.pool,
            Some(auth.id),
            "database.redis_execute",
            "service",
            Some(&id.to_string()),
            json!({ "command": command.preview(), "db": db, "failed": reply.is_err(), "via_mcp": auth.via_mcp }),
            None,
        )
        .await;
    }
    Ok(Json(DbRedisResponse {
        command: command.name.clone(),
        kind: command.kind.as_str().into(),
        reply: reply?,
        elapsed_ms: elapsed(started),
    }))
}

async fn redis_query(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<DbRedisRequest>,
) -> Result<Json<DbRedisResponse>, ApiError> {
    redis_run(&state, &auth, id, body, false).await
}

async fn redis_execute(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<DbRedisRequest>,
) -> Result<Json<DbRedisResponse>, ApiError> {
    redis_run(&state, &auth, id, body, true).await
}

async fn redis_script(
    console: &Console,
    db: u8,
    script: &str,
    keys: &[&str],
    args: Vec<String>,
) -> Result<Value, ApiError> {
    let output = run(
        console,
        console::redis_script(&console.info.password, db, script, keys, &args),
        20,
        false,
    )
    .await?;
    if let Some(error) = output.error {
        return Err(client_error(console, &error));
    }
    let text = output.stdout.trim_end();
    if let Some(error) = text
        .strip_prefix("(error)")
        .or_else(|| text.strip_prefix("ERR"))
    {
        return Err(bad("query_failed", console.redact(error.trim())));
    }
    serde_json::from_str(text).map_err(|_| {
        bad(
            "query_failed",
            console.redact(text.lines().next().unwrap_or("unexpected reply")),
        )
    })
}

/// cjson encodes an empty Lua table as `{}`.
fn as_list(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

async fn keys(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<KeysQuery>,
) -> Result<Json<DbKeyPage>, ApiError> {
    let console = open(&state, &auth, id, Need::Read).await?;
    console.require_redis()?;
    let db = redis_db(query.db)?;
    let cursor = query.cursor.unwrap_or_else(|| "0".into());
    if cursor.is_empty() || cursor.len() > 20 || !cursor.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad(
            "invalid_cursor",
            "cursor must be the number returned by the previous page (start with 0).",
        ));
    }
    let pattern = query
        .pattern
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "*".into());
    if pattern.len() > 512 || pattern.contains('\0') {
        return Err(bad(
            "invalid_pattern",
            "pattern must be at most 512 characters.",
        ));
    }
    let count = query.count.unwrap_or(200).clamp(1, 1000);
    let kind = query.kind.unwrap_or_default();
    if !kind.is_empty()
        && !matches!(
            kind.as_str(),
            "string" | "list" | "set" | "zset" | "hash" | "stream"
        )
    {
        return Err(bad(
            "invalid_type",
            "type must be string, list, set, zset, hash, or stream.",
        ));
    }
    let reply = redis_script(
        &console,
        db,
        console::REDIS_SCAN_SCRIPT,
        &[],
        vec![cursor, pattern, count.to_string(), kind],
    )
    .await?;
    let keys = as_list(reply.get("keys"))
        .into_iter()
        .filter_map(|entry| {
            let fields = entry.as_array()?;
            Some(DbKey {
                key: fields.first()?.as_str()?.to_owned(),
                kind: fields
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                ttl_ms: fields.get(2).and_then(Value::as_i64).unwrap_or(-1),
                memory_bytes: fields.get(3).and_then(Value::as_i64).unwrap_or(0),
            })
        })
        .collect();
    Ok(Json(DbKeyPage {
        cursor: reply
            .get("cursor")
            .and_then(Value::as_str)
            .unwrap_or("0")
            .to_owned(),
        keys,
    }))
}

async fn key(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<KeyQuery>,
) -> Result<Json<DbKeyDetail>, ApiError> {
    let console = open(&state, &auth, id, Need::Read).await?;
    console.require_redis()?;
    let db = redis_db(query.db)?;
    if query.key.is_empty() || query.key.len() > 4096 || query.key.contains('\0') {
        return Err(bad("invalid_key", "key must be 1 to 4096 bytes."));
    }
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let reply = redis_script(
        &console,
        db,
        console::REDIS_KEY_SCRIPT,
        &[&query.key],
        vec![limit.to_string()],
    )
    .await?;
    let kind = reply
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_owned();
    if kind == "none" {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("Key {:?} does not exist in db {db}.", query.key),
        ));
    }
    let length = reply.get("length").and_then(Value::as_i64);
    let value = match kind.as_str() {
        "string" => reply.get("value").cloned().unwrap_or(Value::Null),
        "list" | "set" => Value::Array(as_list(reply.get("items"))),
        "hash" | "zset" => Value::Array(as_list(reply.get("pairs"))),
        "stream" => Value::Array(as_list(reply.get("entries"))),
        _ => Value::Null,
    };
    let shown = match &value {
        Value::Array(items) => items.len() as i64,
        Value::String(text) => text.len() as i64,
        _ => 0,
    };
    Ok(Json(DbKeyDetail {
        key: query.key,
        kind,
        ttl_ms: reply.get("ttl_ms").and_then(Value::as_i64).unwrap_or(-1),
        memory_bytes: reply.get("memory_bytes").and_then(Value::as_i64),
        length,
        truncated: length.is_some_and(|total| total > shown),
        value,
    }))
}

// --------------------------------------------------------------- sessions

async fn activity(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<DbSession>>, ApiError> {
    let console = open(&state, &auth, id, Need::Read).await?;
    if console.info.engine == Engine::Redis {
        let output = run(
            &console,
            console::redis_raw(&console.info.password, 0, &["CLIENT", "LIST"]),
            15,
            false,
        )
        .await?;
        if let Some(error) = output.error {
            return Err(client_error(&console, &error));
        }
        return Ok(Json(
            output.stdout.lines().filter_map(redis_client).collect(),
        ));
    }
    let (sql, login) = match console.dialect()? {
        SqlDialect::Postgres => (console::PG_ACTIVITY_SQL, console.login()),
        SqlDialect::Mysql => (console::MYSQL_ACTIVITY_SQL, console.admin_login()),
    };
    let result = catalog(&console, &login, sql).await?;
    Ok(Json(
        result
            .records()
            .into_iter()
            .map(|row| {
                let text = |name: &str| {
                    row.get(name)
                        .copied()
                        .flatten()
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                DbSession {
                    id: text("id").unwrap_or_default(),
                    user_name: text("user_name"),
                    database: text("database"),
                    client: text("client"),
                    state: text("state"),
                    duration_secs: parse_i64(text("duration_secs").as_deref()),
                    waiting_on: text("waiting_on"),
                    query: text("query"),
                    blocked_by: text("blocked_by").filter(|v| v != "{}"),
                }
            })
            .collect(),
    ))
}

fn redis_client(line: &str) -> Option<DbSession> {
    let fields = console::redis_info_fields(&line.replace(' ', ","));
    let id = fields.get("id")?.clone();
    let get = |name: &str| fields.get(name).filter(|v| !v.is_empty()).cloned();
    Some(DbSession {
        id,
        user_name: get("user"),
        database: get("db").map(|db| format!("db{db}")),
        client: get("addr"),
        state: get("flags").map(|flags| {
            if flags.contains('b') {
                "blocked".into()
            } else if get("idle").as_deref() == Some("0") {
                "active".into()
            } else {
                "idle".into()
            }
        }),
        duration_secs: get("age").and_then(|v| v.parse().ok()),
        waiting_on: None,
        query: get("cmd"),
        blocked_by: None,
    })
}

async fn cancel(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, session)): Path<(Uuid, String)>,
    Json(body): Json<DbCancelRequest>,
) -> Result<Json<DbCancelResult>, ApiError> {
    let console = open(&state, &auth, id, Need::Write).await?;
    if session.is_empty() || session.len() > 20 || !session.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad(
            "invalid_session",
            "session must be a numeric id from …/db/activity.",
        ));
    }
    let terminate = body.terminate.unwrap_or(false);
    let ok = match console.info.engine {
        Engine::Redis => {
            let reply = redis_json(
                &console,
                0,
                vec!["CLIENT".into(), "KILL".into(), "ID".into(), session.clone()],
            )
            .await?;
            reply.as_i64().unwrap_or(0) > 0
        }
        Engine::Postgres => {
            let function = if terminate {
                "pg_terminate_backend"
            } else {
                "pg_cancel_backend"
            };
            let statements = console::split_sql(
                &format!("SELECT {function}({session}) AS ok"),
                SqlDialect::Postgres,
            )
            .map_err(statement_error)?;
            let token = nonce();
            let tool = console::pg_write_command(
                &console.login(),
                &statements,
                console::WritePlan {
                    transactional: false,
                },
                console.catalog_limits(),
                &token,
            );
            let output = run(&console, tool, 20, false).await?;
            if let Some(error) = output.error {
                return Err(client_error(&console, &error));
            }
            let parts = console::split_marked(&output.stdout, &token);
            parts
                .get(1)
                .and_then(|part| console::psql_segment(part, true, 1).result)
                .is_some_and(|result| result.get(0, "ok") == Some("t"))
        }
        Engine::Mysql | Engine::Mariadb => {
            let sql = if terminate {
                format!("KILL {session}")
            } else {
                format!("KILL QUERY {session}")
            };
            let statements =
                console::split_sql(&sql, SqlDialect::Mysql).map_err(statement_error)?;
            let tool = console::mysql_write_command(
                &console.admin_login(),
                &statements,
                console::WritePlan {
                    transactional: false,
                },
                console.catalog_limits(),
                &nonce(),
            )
            .map_err(statement_error)?;
            let output = run(&console, tool, 20, false).await?;
            if let Some(error) = output.error {
                return Err(client_error(&console, &error));
            }
            true
        }
        Engine::Mongo => false,
    };
    audit::record(
        &state.pool,
        Some(auth.id),
        if terminate {
            "database.session_terminate"
        } else {
            "database.session_cancel"
        },
        "service",
        Some(&id.to_string()),
        json!({ "session": session, "ok": ok, "via_mcp": auth.via_mcp }),
        None,
    )
    .await;
    Ok(Json(DbCancelResult {
        session,
        terminated: terminate,
        ok,
    }))
}

// ---------------------------------------------------------------- sampler

#[derive(PartialEq, Eq)]
pub(crate) struct SampleTarget {
    container: String,
    database: String,
    port: Option<u16>,
}

/// Overview numbers and their database target, for the metrics sampler.
pub(crate) async fn sample_stats(
    state: &AppState,
    service_id: Uuid,
) -> Result<(SampleTarget, Vec<DbStat>), ApiError> {
    let compose = compose_databases::find(state, service_id).await?;
    let settings = load_settings(state, service_id, compose.as_ref()).await?;
    let console = connect(state, service_id, compose, settings).await?;
    let (_, stats) = collect_stats(&console).await?;
    let target = SampleTarget {
        container: console.container,
        database: console.info.database,
        port: console.loopback_port,
    };
    Ok((target, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_statements_need_confirmation() {
        let error = confirm_or_explain(
            &[(1, "DROP permanently removes an object and its data")],
            false,
        )
        .unwrap_err();
        assert!(error.public_message().contains("Statement 2: DROP"));
        assert!(error.public_message().contains("confirm_destructive: true"));
        assert!(confirm_or_explain(&[(0, "x")], true).is_ok());
        assert!(confirm_or_explain(&[], false).is_ok());
    }

    #[test]
    fn reads_reject_writes_and_scripts() {
        assert!(single_read("SELECT 1", SqlDialect::Postgres).is_ok());
        let error = single_read("SELECT 1; SELECT 2", SqlDialect::Postgres).unwrap_err();
        assert!(error.public_message().contains("exactly one statement"));
        let error = single_read("DELETE FROM t", SqlDialect::Postgres).unwrap_err();
        assert!(error.public_message().contains("POST …/db/execute"));
        assert!(single_read("SELECT pg_terminate_backend(1)", SqlDialect::Postgres).is_err());
    }

    #[test]
    fn redis_client_list_lines() {
        let session = redis_client("id=29 addr=127.0.0.1:58450 laddr=127.0.0.1:6379 fd=13 name= age=12 idle=0 flags=N db=0 cmd=client|list user=default").unwrap();
        assert_eq!(session.id, "29");
        assert_eq!(session.duration_secs, Some(12));
        assert_eq!(session.state.as_deref(), Some("active"));
        assert_eq!(session.database.as_deref(), Some("db0"));
        assert!(redis_client("").is_none());
    }

    #[test]
    fn redis_db_bounds() {
        assert_eq!(redis_db(None).unwrap(), 0);
        assert!(redis_db(Some(16)).is_err());
    }
}
