//! Multi-primary / dual-primary cluster management, one-command join bootstrap,
//! database WebSocket tunnel, and active-active service replication endpoints.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::Json;
use bytes::Bytes;
use chrono::{DateTime, Duration, Utc};
use dymini_panel_core::{validate_name, NodeDriver, MAX_TUNNEL_REPLICAS};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::audit;
use crate::auth::{self, AuthUser};
use crate::cloudflare as cf;
use crate::error::ApiError;
use crate::routes::agents::join_url;
use crate::routes::catalog::{bad, conflict, core_error, not_found};
use crate::state::AppState;
use crate::tunnel::TunnelReplica;

const JOIN_TOKEN_HOURS: i64 = 1;
const INSTALL_PRIMARY_SCRIPT: &str = include_str!("../../../../deploy/install-primary.sh");

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/v1/cluster/primaries",
            get(list_primaries).post(create_primary),
        )
        .route(
            "/api/v1/cluster/primaries/{id}",
            patch(update_primary).delete(delete_primary),
        )
        .route(
            "/api/v1/cluster/primaries/{id}/join-token",
            post(rotate_primary_join_token),
        )
        .route("/api/v1/cluster/join", post(join_cluster))
        .route("/api/v1/cluster/db-tunnel", get(db_tunnel))
        .route(
            "/api/v1/cluster/service-db-tunnel/{id}",
            get(service_db_tunnel),
        )
        .route("/api/v1/cluster/settings", patch(update_cluster_settings))
        .route("/install-primary.sh", get(install_primary_script))
        .route(
            "/api/v1/services/{id}/replication",
            get(get_service_replication).patch(update_service_replication),
        )
        .route(
            "/api/v1/services/{id}/database-ha",
            get(get_database_ha).patch(update_database_ha),
        )
        .route(
            "/api/v1/services/{id}/database-ha/promote",
            post(promote_database_ha),
        )
}

#[derive(Serialize, ToSchema)]
pub struct PrimaryNodeView {
    pub id: Uuid,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub public_ip: Option<String>,
    pub peer_url: Option<String>,
    pub hostname: Option<String>,
    pub docker_version: Option<String>,
    pub os_info: Option<String>,
    pub cpu_count: Option<i32>,
    pub memory_bytes: Option<i64>,
    pub cluster_version: Option<String>,
    pub is_self: bool,
    pub is_leader: bool,
    pub tunnel_enabled: bool,
    pub tunnel_replicas: i32,
    pub tunnel_replicas_running: i32,
    pub tunnel_replicas_detail: Vec<TunnelReplica>,
    pub has_pending_join_token: bool,
    pub join_token_expires_at: Option<DateTime<Utc>>,
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    pub last_cluster_sync_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct ReplicatedServiceSummary {
    pub service_id: Uuid,
    pub service_name: String,
    pub status: String,
    pub current_image: Option<String>,
    pub nodes_ready: usize,
    pub nodes_total: usize,
}

#[derive(Serialize, ToSchema)]
pub struct HaDatabaseSummary {
    pub service_id: Uuid,
    pub service_name: String,
    pub engine: String,
    pub status: String,
    pub ha_mode: String,
    pub ha_transition_state: String,
    pub ha_last_error: Option<String>,
    pub ha_rolled_back_at: Option<DateTime<Utc>>,
    pub primary_server_id: Option<Uuid>,
    pub primary_server_name: Option<String>,
    pub nodes_ready: usize,
    pub nodes_total: usize,
}

#[derive(Serialize, ToSchema)]
pub struct ClusterOverview {
    pub self_node_id: Option<Uuid>,
    pub tunnel_id: Option<String>,
    pub tunnel_name: String,
    pub tunnel_published: bool,
    pub total_connections: Option<usize>,
    pub auto_database_ha: bool,
    pub auto_database_ha_failover: bool,
    pub primaries: Vec<PrimaryNodeView>,
    pub replicated_services: Vec<ReplicatedServiceSummary>,
    pub ha_databases: Vec<HaDatabaseSummary>,
}

#[derive(Deserialize, ToSchema)]
pub struct UpdateClusterSettings {
    pub auto_database_ha: Option<bool>,
    pub auto_database_ha_failover: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub struct ClusterSettingsView {
    pub auto_database_ha: bool,
    pub auto_database_ha_failover: bool,
    pub auto_converted_count: usize,
}

#[derive(Deserialize, ToSchema)]
pub struct UpdateDatabaseHa {
    pub ha_enabled: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct PromoteDatabaseHa {
    pub target_server_id: Uuid,
}

#[derive(Serialize, ToSchema)]
pub struct DatabaseHaNodeStatus {
    pub server_id: Uuid,
    pub server_name: String,
    pub server_status: String,
    pub role: String,
    pub container_name: Option<String>,
    pub state: String,
    pub replication_lag_bytes: Option<i64>,
    pub replication_lag_seconds: Option<f64>,
    pub wal_lsn: Option<String>,
    pub last_sync_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, ToSchema)]
pub struct DatabaseHaView {
    pub service_id: Uuid,
    pub engine: String,
    pub ha_enabled: bool,
    pub ha_opt_out: bool,
    pub ha_mode: String,
    pub ha_transition_state: String,
    pub ha_last_error: Option<String>,
    pub ha_transition_started_at: Option<DateTime<Utc>>,
    pub ha_rolled_back_at: Option<DateTime<Utc>>,
    pub eligible: bool,
    pub reason: Option<String>,
    pub primary_server_id: Option<Uuid>,
    pub read_replica_host: Option<String>,
    pub nodes: Vec<DatabaseHaNodeStatus>,
}

#[derive(Deserialize, ToSchema)]
pub struct CreatePrimaryNode {
    pub name: String,
    pub public_ip: Option<String>,
    /// Optional direct HTTP origin URL (e.g. `http://10.0.0.2:8081`) for peer forwarding.
    pub peer_url: Option<String>,
    /// Database mode for this primary node: `bridge` (default, tunnels PostgreSQL over HTTPS/WSS)
    /// or `direct` (connects directly to a shared PostgreSQL URL).
    pub database_mode: Option<String>,
    /// Custom shared PostgreSQL URL when `database_mode` is `direct`.
    pub database_url: Option<String>,
    /// Optional direct panel URL used by `db-bridge` to reach the database-hosting primary.
    pub bridge_url: Option<String>,
    /// Run `cloudflared` connectors with the shared Cloudflare Tunnel token on this primary.
    pub tunnel_enabled: Option<bool>,
    /// Number of `cloudflared` connectors (0 to 5) on this primary node.
    pub tunnel_replicas: Option<i64>,
    /// Close public ports 80/443/3000 on this primary node (recommended when using Cloudflare Tunnel).
    #[serde(default)]
    pub close_ports: bool,
}

#[derive(Serialize, ToSchema)]
pub struct CreatedPrimaryNode {
    pub node: PrimaryNodeView,
    pub join_token: String,
    pub join_command: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Deserialize, ToSchema)]
pub struct UpdatePrimaryNode {
    pub name: Option<String>,
    pub public_ip: Option<String>,
    pub peer_url: Option<String>,
    pub tunnel_enabled: Option<bool>,
    pub tunnel_replicas: Option<i64>,
}

#[derive(Deserialize, ToSchema, Default)]
pub struct RotatePrimaryJoinToken {
    pub database_mode: Option<String>,
    pub database_url: Option<String>,
    pub bridge_url: Option<String>,
    pub close_ports: Option<bool>,
    pub tunnel_replicas: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub struct PrimaryJoinToken {
    pub join_token: String,
    pub join_command: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Deserialize, ToSchema)]
pub struct ClusterJoinRequest {
    pub join_token: String,
    #[serde(default)]
    pub hostname: String,
}

#[derive(Serialize, ToSchema)]
pub struct ClusterJoinTunnel {
    pub tunnel_id: String,
    pub tunnel_token: String,
    pub cloudflared_image: String,
    pub replicas: i32,
}

#[derive(Serialize, ToSchema)]
pub struct ClusterJoinResponse {
    pub node_id: Uuid,
    pub node_name: String,
    pub master_key_hex: String,
    pub database_mode: String,
    pub database_url: String,
    pub bridge_token: Option<String>,
    pub bridge_upstream: Option<String>,
    pub bridge_url_explicit: bool,
    pub public_url: String,
    pub cookie_secure: bool,
    pub close_ports: bool,
    pub peer_url: Option<String>,
    pub panel_version: String,
    pub panel_image: String,
    pub cache_image: String,
    pub edge_image: String,
    pub tunnel: Option<ClusterJoinTunnel>,
}

#[derive(Deserialize, ToSchema)]
pub struct UpdateServiceReplication {
    pub cluster_replicated: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ServiceNodeStatus {
    pub server_id: Uuid,
    pub server_name: String,
    pub server_status: String,
    pub container_name: Option<String>,
    pub image_ref: Option<String>,
    pub generation: Option<i32>,
    pub state: String,
    pub last_error: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, ToSchema)]
pub struct ServiceReplicationView {
    pub service_id: Uuid,
    pub cluster_replicated: bool,
    pub eligible: bool,
    pub reason: Option<String>,
    pub nodes: Vec<ServiceNodeStatus>,
}

#[derive(sqlx::FromRow)]
struct PrimaryRow {
    id: Uuid,
    name: String,
    kind: String,
    status: String,
    public_ip: Option<String>,
    peer_url: Option<String>,
    hostname: Option<String>,
    docker_version: Option<String>,
    os_info: Option<String>,
    cpu_count: Option<i32>,
    memory_bytes: Option<i64>,
    cluster_version: Option<String>,
    is_cluster_leader: bool,
    tunnel_enabled: bool,
    tunnel_replicas: i32,
    tunnel_replicas_running: i32,
    tunnel_status: Option<Value>,
    cluster_join_token_hash: Option<String>,
    cluster_join_expires_at: Option<DateTime<Utc>>,
    last_heartbeat_at: Option<DateTime<Utc>>,
    last_cluster_sync_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

#[derive(Serialize, Deserialize)]
struct JoinConfigStored {
    database_mode: String,
    database_url_enc_b64: Option<String>,
    bridge_url: Option<String>,
    close_ports: bool,
}

fn validate_optional_http_url(
    label: &str,
    value: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let parsed = url::Url::parse(raw).map_err(|_| {
        bad(
            "invalid_url",
            format!("{label} must be a valid http(s) URL"),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(bad(
            "invalid_url",
            format!("{label} must use http:// or https:// and include a host"),
        ));
    }
    Ok(Some(raw.trim_end_matches('/').to_owned()))
}

fn validate_database_mode(mode: Option<&str>) -> Result<String, ApiError> {
    match mode.unwrap_or("bridge").trim() {
        "bridge" => Ok("bridge".into()),
        "direct" => Ok("direct".into()),
        _ => Err(bad(
            "invalid_database_mode",
            "database_mode must be 'bridge' or 'direct'",
        )),
    }
}

fn validate_database_url(value: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        bad(
            "invalid_database_url",
            "database_url must be a valid PostgreSQL URL",
        )
    })?;
    if !matches!(parsed.scheme(), "postgres" | "postgresql") || parsed.host_str().is_none() {
        return Err(bad(
            "invalid_database_url",
            "database_url must start with postgres:// or postgresql://",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_primary_replicas(value: i64) -> Result<i32, ApiError> {
    if (0..=i64::from(MAX_TUNNEL_REPLICAS)).contains(&value) {
        Ok(value as i32)
    } else {
        Err(bad(
            "invalid_replicas",
            format!("tunnel_replicas must be between 0 and {MAX_TUNNEL_REPLICAS}"),
        ))
    }
}

fn primary_join_command(panel: &str, token: &str) -> String {
    format!(
        "curl -fsSL {panel}/mcp/install-primary.sh | sudo sh -s -- --server {panel} --token {token}"
    )
}

fn row_to_view(
    row: PrimaryRow,
    self_id: Option<Uuid>,
    self_replicas: Option<&[TunnelReplica]>,
) -> PrimaryNodeView {
    let is_self = self_id == Some(row.id);
    let detail = if is_self {
        self_replicas.map(|list| list.to_vec()).unwrap_or_else(|| {
            row.tunnel_status
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default()
        })
    } else {
        row.tunnel_status
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    };
    let running = if is_self && self_replicas.is_some() {
        detail.iter().filter(|r| r.state == "running").count() as i32
    } else {
        row.tunnel_replicas_running
    };
    let pending_token = row.cluster_join_token_hash.is_some()
        && row
            .cluster_join_expires_at
            .is_some_and(|exp| exp > Utc::now());
    PrimaryNodeView {
        id: row.id,
        name: row.name,
        kind: row.kind,
        status: row.status,
        public_ip: row.public_ip,
        peer_url: row.peer_url,
        hostname: row.hostname,
        docker_version: row.docker_version,
        os_info: row.os_info,
        cpu_count: row.cpu_count,
        memory_bytes: row.memory_bytes,
        cluster_version: row.cluster_version,
        is_self,
        is_leader: row.is_cluster_leader,
        tunnel_enabled: row.tunnel_enabled,
        tunnel_replicas: row.tunnel_replicas,
        tunnel_replicas_running: running,
        tunnel_replicas_detail: detail,
        has_pending_join_token: pending_token,
        join_token_expires_at: pending_token
            .then_some(row.cluster_join_expires_at)
            .flatten(),
        last_heartbeat_at: row.last_heartbeat_at,
        last_cluster_sync_at: row.last_cluster_sync_at,
        created_at: row.created_at,
    }
}

async fn load_primary_row(pool: &sqlx::PgPool, id: Uuid) -> Result<Option<PrimaryRow>, ApiError> {
    sqlx::query_as(
        "SELECT id, name, kind, status, public_ip, peer_url, hostname, docker_version, \
                os_info, cpu_count, memory_bytes, cluster_version, is_cluster_leader, \
                tunnel_enabled, tunnel_replicas, tunnel_replicas_running, tunnel_status, \
                cluster_join_token_hash, cluster_join_expires_at, last_heartbeat_at, \
                last_cluster_sync_at, created_at \
         FROM servers \
         WHERE id = $1 AND kind IN ('local', 'primary')",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(ApiError::database)
}

async fn list_primaries(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<ClusterOverview>, ApiError> {
    auth.require_admin()?;
    let self_id = state.self_server_id().await.map_err(ApiError::database)?;
    let self_replicas = crate::cluster::local_tunnel_replicas(&state).await.ok();
    let rows: Vec<PrimaryRow> = sqlx::query_as(
        "SELECT id, name, kind, status, public_ip, peer_url, hostname, docker_version, \
                os_info, cpu_count, memory_bytes, cluster_version, is_cluster_leader, \
                tunnel_enabled, tunnel_replicas, tunnel_replicas_running, tunnel_status, \
                cluster_join_token_hash, cluster_join_expires_at, last_heartbeat_at, \
                last_cluster_sync_at, created_at \
         FROM servers \
         WHERE kind IN ('local', 'primary') \
         ORDER BY (kind = 'local') DESC, created_at",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let primary_count = rows.len();
    let primaries: Vec<PrimaryNodeView> = rows
        .into_iter()
        .map(|row| row_to_view(row, self_id, self_replicas.as_deref()))
        .collect();
    let settings = cf::load(&state.pool).await?;
    let total_connections = match (&settings.tunnel_id, &settings.api_token_enc) {
        (Some(tunnel), Some(_)) => match cf::client(&state, &settings) {
            Ok(client) => client
                .tunnel_connections(&settings.account_id, tunnel)
                .await
                .ok(),
            Err(_) => None,
        },
        _ => None,
    };
    #[derive(sqlx::FromRow)]
    struct RepRow {
        id: Uuid,
        name: String,
        status: String,
        current_image: Option<String>,
        nodes_ready: i64,
    }
    let rep_rows: Vec<RepRow> = sqlx::query_as(
        "SELECT s.id, s.name, s.status, s.current_image, \
                (SELECT COUNT(*) FROM service_node_containers snc \
                 WHERE snc.service_id = s.id AND snc.state = 'running') AS nodes_ready \
         FROM services s \
         WHERE s.cluster_replicated = TRUE \
         ORDER BY s.name",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let replicated_services = rep_rows
        .into_iter()
        .map(|r| ReplicatedServiceSummary {
            service_id: r.id,
            service_name: r.name,
            status: r.status,
            current_image: r.current_image,
            nodes_ready: r.nodes_ready.max(0) as usize,
            nodes_total: primary_count,
        })
        .collect();
    let (auto_database_ha, auto_database_ha_failover): (bool, bool) = sqlx::query_as(
        "SELECT auto_database_ha, auto_database_ha_failover FROM panel_settings WHERE id = TRUE",
    )
    .fetch_one(&state.pool)
    .await
    .map_err(ApiError::database)?;
    #[derive(sqlx::FromRow)]
    struct HaDbRow {
        id: Uuid,
        name: String,
        engine: String,
        status: String,
        ha_mode: String,
        ha_transition_state: String,
        ha_last_error: Option<String>,
        ha_rolled_back_at: Option<DateTime<Utc>>,
        primary_server_id: Option<Uuid>,
        primary_server_name: Option<String>,
        nodes_ready: i64,
    }
    let ha_rows: Vec<HaDbRow> = sqlx::query_as(
        "SELECT s.id, s.name, COALESCE(s.spec->>'engine', 'unknown') AS engine, s.status, s.ha_mode, \
                s.ha_transition_state, s.ha_last_error, s.ha_rolled_back_at, \
                COALESCE(s.ha_primary_server_id, s.server_id) AS primary_server_id, \
                psv.name AS primary_server_name, \
                (SELECT COUNT(*) FROM database_ha_nodes n \
                 WHERE n.service_id = s.id AND n.state IN ('primary', 'streaming')) AS nodes_ready \
         FROM services s \
         LEFT JOIN servers psv ON psv.id = COALESCE(s.ha_primary_server_id, s.server_id) \
         WHERE s.kind = 'database' AND (s.ha_enabled = TRUE OR s.ha_transition_state = 'rolled_back') \
         ORDER BY s.name",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let ha_databases = ha_rows
        .into_iter()
        .map(|r| HaDatabaseSummary {
            service_id: r.id,
            service_name: r.name,
            engine: r.engine,
            status: r.status,
            ha_mode: r.ha_mode,
            ha_transition_state: r.ha_transition_state,
            ha_last_error: r.ha_last_error,
            ha_rolled_back_at: r.ha_rolled_back_at,
            primary_server_id: r.primary_server_id,
            primary_server_name: r.primary_server_name,
            nodes_ready: r.nodes_ready.max(0) as usize,
            nodes_total: primary_count,
        })
        .collect();
    Ok(Json(ClusterOverview {
        self_node_id: self_id,
        tunnel_id: settings.tunnel_id,
        tunnel_name: settings.tunnel_name,
        tunnel_published: settings.tunnel_published,
        total_connections,
        auto_database_ha,
        auto_database_ha_failover,
        primaries,
        replicated_services,
        ha_databases,
    }))
}

async fn update_cluster_settings(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(body): Json<UpdateClusterSettings>,
) -> Result<Json<ClusterSettingsView>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let (auto_database_ha, auto_database_ha_failover): (bool, bool) = sqlx::query_as(
        "UPDATE panel_settings \
         SET auto_database_ha = COALESCE($1, auto_database_ha), \
             auto_database_ha_failover = COALESCE($2, auto_database_ha_failover), \
             updated_at = now() \
         WHERE id = TRUE \
         RETURNING auto_database_ha, auto_database_ha_failover",
    )
    .bind(body.auto_database_ha)
    .bind(body.auto_database_ha_failover)
    .fetch_one(&state.pool)
    .await
    .map_err(ApiError::database)?;

    let auto_converted_count = if auto_database_ha {
        crate::database_ha::auto_enable_for_cluster(&state)
            .await
            .unwrap_or(0)
    } else {
        0
    };
    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    audit::record(
        &state.pool,
        Some(auth.id),
        "cluster.settings.update",
        "cluster",
        None,
        json!({
            "auto_database_ha": auto_database_ha,
            "auto_database_ha_failover": auto_database_ha_failover,
            "auto_converted_count": auto_converted_count,
        }),
        None,
    )
    .await;
    Ok(Json(ClusterSettingsView {
        auto_database_ha,
        auto_database_ha_failover,
        auto_converted_count,
    }))
}

async fn create_primary(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Json(body): Json<CreatePrimaryNode>,
) -> Result<(StatusCode, Json<CreatedPrimaryNode>), ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    validate_name(&body.name).map_err(core_error)?;
    let database_mode = validate_database_mode(body.database_mode.as_deref())?;
    let peer_url = validate_optional_http_url("peer_url", body.peer_url.as_deref())?;
    let bridge_url = validate_optional_http_url("bridge_url", body.bridge_url.as_deref())?;
    let database_url_enc_b64 = match body
        .database_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(url) => {
            let valid = validate_database_url(url)?;
            let enc = state.cipher.encrypt(valid.as_bytes()).map_err(core_error)?;
            Some(base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                enc,
            ))
        }
        None => None,
    };
    let cf_settings = cf::load(&state.pool).await?;
    let tunnel_enabled = body.tunnel_enabled.unwrap_or(true);
    let tunnel_replicas = validate_primary_replicas(
        body.tunnel_replicas
            .unwrap_or_else(|| i64::from(cf_settings.replicas)),
    )?;
    let join_token = auth::random_token("pjoin");
    let join_hash = auth::sha256_hex(&join_token);
    let expires_at = Utc::now() + Duration::hours(JOIN_TOKEN_HOURS);
    let join_config = serde_json::to_value(JoinConfigStored {
        database_mode: database_mode.clone(),
        database_url_enc_b64,
        bridge_url,
        close_ports: body.close_ports,
    })
    .map_err(|_| {
        bad(
            "invalid_config",
            "could not encode primary join configuration",
        )
    })?;

    let inserted: Result<PrimaryRow, sqlx::Error> = sqlx::query_as(
        "INSERT INTO servers \
            (name, kind, status, public_ip, peer_url, description, \
             tunnel_enabled, tunnel_replicas, \
             cluster_join_token_hash, cluster_join_expires_at, cluster_join_config) \
         VALUES ($1, 'primary', 'pending', $2, $3, 'Primary cluster node', $4, $5, $6, $7, $8) \
         RETURNING id, name, kind, status, public_ip, peer_url, hostname, docker_version, \
                   os_info, cpu_count, memory_bytes, cluster_version, is_cluster_leader, \
                   tunnel_enabled, tunnel_replicas, tunnel_replicas_running, tunnel_status, \
                   cluster_join_token_hash, cluster_join_expires_at, last_heartbeat_at, \
                   last_cluster_sync_at, created_at",
    )
    .bind(&body.name)
    .bind(
        body.public_ip
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty()),
    )
    .bind(&peer_url)
    .bind(tunnel_enabled)
    .bind(tunnel_replicas)
    .bind(&join_hash)
    .bind(expires_at)
    .bind(join_config)
    .fetch_one(&state.pool)
    .await;

    let row = match inserted {
        Ok(row) => row,
        Err(error)
            if matches!(
                error.as_database_error().and_then(|db| db.code()),
                Some(code) if code == "23505"
            ) =>
        {
            return Err(conflict(
                "name_taken",
                "a server with that name already exists",
            ));
        }
        Err(error) => return Err(ApiError::database(error)),
    };

    let panel = join_url(&state, &headers).await?;
    let join_command = primary_join_command(&panel, &join_token);
    audit::record(
        &state.pool,
        Some(auth.id),
        "cluster.primary.create",
        "server",
        Some(&row.id.to_string()),
        json!({
            "name": row.name,
            "database_mode": database_mode,
            "tunnel_enabled": tunnel_enabled,
            "tunnel_replicas": tunnel_replicas,
            "close_ports": body.close_ports,
        }),
        None,
    )
    .await;
    let self_id = state.self_server_id().await.map_err(ApiError::database)?;
    Ok((
        StatusCode::CREATED,
        Json(CreatedPrimaryNode {
            node: row_to_view(row, self_id, None),
            join_token,
            join_command,
            expires_at,
        }),
    ))
}

async fn update_primary(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdatePrimaryNode>,
) -> Result<Json<PrimaryNodeView>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let Some(_existing) = load_primary_row(&state.pool, id).await? else {
        return Err(not_found("primary node not found"));
    };
    if let Some(name) = &body.name {
        validate_name(name).map_err(core_error)?;
    }
    let peer_url_update = match &body.peer_url {
        Some(raw) if raw.trim().is_empty() => Some(None),
        Some(raw) => Some(validate_optional_http_url("peer_url", Some(raw))?),
        None => None,
    };
    let replicas = match body.tunnel_replicas {
        Some(v) => Some(validate_primary_replicas(v)?),
        None => None,
    };
    let updated: Result<PrimaryRow, sqlx::Error> = sqlx::query_as(
        "UPDATE servers \
         SET name = COALESCE($2, name), \
             public_ip = COALESCE($3, public_ip), \
             peer_url = CASE WHEN $4 THEN $5 ELSE peer_url END, \
             tunnel_enabled = COALESCE($6, tunnel_enabled), \
             tunnel_replicas = COALESCE($7, tunnel_replicas), \
             updated_at = now() \
         WHERE id = $1 AND kind IN ('local', 'primary') \
         RETURNING id, name, kind, status, public_ip, peer_url, hostname, docker_version, \
                   os_info, cpu_count, memory_bytes, cluster_version, is_cluster_leader, \
                   tunnel_enabled, tunnel_replicas, tunnel_replicas_running, tunnel_status, \
                   cluster_join_token_hash, cluster_join_expires_at, last_heartbeat_at, \
                   last_cluster_sync_at, created_at",
    )
    .bind(id)
    .bind(body.name.as_deref())
    .bind(body.public_ip.as_deref())
    .bind(peer_url_update.is_some())
    .bind(peer_url_update.flatten())
    .bind(body.tunnel_enabled)
    .bind(replicas)
    .fetch_one(&state.pool)
    .await;
    let row = match updated {
        Ok(row) => row,
        Err(error)
            if matches!(
                error.as_database_error().and_then(|db| db.code()),
                Some(code) if code == "23505"
            ) =>
        {
            return Err(conflict(
                "name_taken",
                "a server with that name already exists",
            ));
        }
        Err(error) => return Err(ApiError::database(error)),
    };
    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    audit::record(
        &state.pool,
        Some(auth.id),
        "cluster.primary.update",
        "server",
        Some(&id.to_string()),
        json!({
            "tunnel_enabled": row.tunnel_enabled,
            "tunnel_replicas": row.tunnel_replicas,
        }),
        None,
    )
    .await;
    let self_id = state.self_server_id().await.map_err(ApiError::database)?;
    Ok(Json(row_to_view(row, self_id, None)))
}

async fn rotate_primary_join_token(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Option<Json<RotatePrimaryJoinToken>>,
) -> Result<Json<PrimaryJoinToken>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let Some(existing) = load_primary_row(&state.pool, id).await? else {
        return Err(not_found("primary node not found"));
    };
    if existing.kind == "local" {
        return Err(conflict(
            "local_primary",
            "the initial local primary node does not use a join token",
        ));
    }
    let body = body.map(|Json(v)| v).unwrap_or_default();
    let database_mode = validate_database_mode(body.database_mode.as_deref())?;
    let bridge_url = validate_optional_http_url("bridge_url", body.bridge_url.as_deref())?;
    let database_url_enc_b64 = match body
        .database_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(url) => {
            let valid = validate_database_url(url)?;
            let enc = state.cipher.encrypt(valid.as_bytes()).map_err(core_error)?;
            Some(base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                enc,
            ))
        }
        None => None,
    };
    let replicas = match body.tunnel_replicas {
        Some(v) => Some(validate_primary_replicas(v)?),
        None => None,
    };
    let join_token = auth::random_token("pjoin");
    let join_hash = auth::sha256_hex(&join_token);
    let expires_at = Utc::now() + Duration::hours(JOIN_TOKEN_HOURS);
    let join_config = serde_json::to_value(JoinConfigStored {
        database_mode,
        database_url_enc_b64,
        bridge_url,
        close_ports: body.close_ports.unwrap_or(false),
    })
    .map_err(|_| {
        bad(
            "invalid_config",
            "could not encode primary join configuration",
        )
    })?;

    sqlx::query(
        "UPDATE servers \
         SET cluster_join_token_hash = $2, \
             cluster_join_expires_at = $3, \
             cluster_join_config = $4, \
             tunnel_replicas = COALESCE($5, tunnel_replicas), \
             updated_at = now() \
         WHERE id = $1",
    )
    .bind(id)
    .bind(&join_hash)
    .bind(expires_at)
    .bind(join_config)
    .bind(replicas)
    .execute(&state.pool)
    .await
    .map_err(ApiError::database)?;

    let panel = join_url(&state, &headers).await?;
    let join_command = primary_join_command(&panel, &join_token);
    audit::record(
        &state.pool,
        Some(auth.id),
        "cluster.primary.join_token",
        "server",
        Some(&id.to_string()),
        json!({}),
        None,
    )
    .await;
    Ok(Json(PrimaryJoinToken {
        join_token,
        join_command,
        expires_at,
    }))
}

async fn delete_primary(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let Some(existing) = load_primary_row(&state.pool, id).await? else {
        return Err(not_found("primary node not found"));
    };
    if existing.kind == "local" || crate::nodes::is_self_server(&state, id).await? {
        return Err(conflict(
            "cannot_remove_self",
            "cannot remove the active primary node serving this request",
        ));
    }
    let services: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM services WHERE server_id = $1")
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .map_err(ApiError::database)?;
    if services > 0 {
        return Err(conflict(
            "server_in_use",
            "move or delete services assigned to this primary node before removing it",
        ));
    }
    sqlx::query("DELETE FROM servers WHERE id = $1 AND kind = 'primary'")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    audit::record(
        &state.pool,
        Some(auth.id),
        "cluster.primary.delete",
        "server",
        Some(&id.to_string()),
        json!({ "name": existing.name }),
        None,
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

fn rewrite_database_url_for_bridge(database_url: &str) -> Result<String, ApiError> {
    let mut parsed = url::Url::parse(database_url)
        .map_err(|_| bad("invalid_database_url", "DATABASE_URL could not be parsed"))?;
    parsed
        .set_host(Some("dymini-panel-db-bridge"))
        .map_err(|_| {
            bad(
                "invalid_database_url",
                "could not rewrite DATABASE_URL host",
            )
        })?;
    parsed.set_port(Some(5432)).map_err(|_| {
        bad(
            "invalid_database_url",
            "could not rewrite DATABASE_URL port",
        )
    })?;
    Ok(parsed.into())
}

async fn join_cluster(
    State(state): State<AppState>,
    auth::OptionalPeer(peer): auth::OptionalPeer,
    headers: HeaderMap,
    Json(body): Json<ClusterJoinRequest>,
) -> Result<Json<ClusterJoinResponse>, ApiError> {
    let ip = auth::client_ip(&headers, peer, &state.config.trusted_proxies);
    if state
        .login_limiter
        .check_key(&format!("cluster-join:{ip}"))
        .is_err()
    {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many cluster join attempts",
        ));
    }
    let token = body.join_token.trim();
    if token.is_empty() || token.len() > 200 {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_join_token",
            "the primary join token is invalid or expired",
        ));
    }
    let join_hash = auth::sha256_hex(token);
    let node_token = auth::random_token("pnode");
    let node_token_hash = auth::sha256_hex(&node_token);
    let hostname = body.hostname.trim().chars().take(253).collect::<String>();

    // Consume the one-time join token atomically so it can never be replayed.
    #[derive(sqlx::FromRow)]
    struct JoinedRow {
        id: Uuid,
        name: String,
        peer_url: Option<String>,
        tunnel_enabled: bool,
        tunnel_replicas: i32,
        cluster_join_config: Option<Value>,
    }
    let mut tx = state.pool.begin().await.map_err(ApiError::database)?;
    let row: Option<JoinedRow> = sqlx::query_as(
        "SELECT id, name, peer_url, tunnel_enabled, tunnel_replicas, cluster_join_config \
         FROM servers \
         WHERE kind = 'primary' \
           AND cluster_join_token_hash = $1 \
           AND cluster_join_expires_at > now() \
         FOR UPDATE",
    )
    .bind(&join_hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::database)?;
    let Some(row) = row else {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_join_token",
            "the primary join token is invalid or expired",
        ));
    };
    sqlx::query(
        "UPDATE servers \
         SET cluster_token_hash = $2, \
             cluster_join_token_hash = NULL, \
             cluster_join_expires_at = NULL, \
             cluster_join_config = NULL, \
             hostname = COALESCE(NULLIF($3, ''), hostname), \
             enrolled_at = now(), \
             updated_at = now() \
         WHERE id = $1",
    )
    .bind(row.id)
    .bind(&node_token_hash)
    .bind(&hostname)
    .execute(&mut *tx)
    .await
    .map_err(ApiError::database)?;
    tx.commit().await.map_err(ApiError::database)?;

    let stored: JoinConfigStored = row
        .cluster_join_config
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(JoinConfigStored {
            database_mode: "bridge".into(),
            database_url_enc_b64: None,
            bridge_url: None,
            close_ports: false,
        });

    let panel = join_url(&state, &headers).await?;
    let (database_url, bridge_token, bridge_upstream) = if stored.database_mode == "direct" {
        let url = match stored.database_url_enc_b64 {
            Some(b64) => {
                let raw = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64)
                    .map_err(|_| bad("crypto_error", "stored database URL is corrupt"))?;
                let bytes = state.cipher.decrypt(&raw).map_err(core_error)?;
                String::from_utf8(bytes)
                    .map_err(|_| bad("crypto_error", "stored database URL is not UTF-8"))?
            }
            None => state.config.database_url.clone(),
        };
        (url, None, None)
    } else {
        let bridged_db = rewrite_database_url_for_bridge(&state.config.database_url)?;
        let base = stored.bridge_url.as_deref().unwrap_or(&panel);
        let upstream = format!(
            "{}/mcp/api/v1/cluster/db-tunnel",
            base.trim_end_matches('/')
        );
        (bridged_db, Some(node_token), Some(upstream))
    };

    let cf_settings = cf::load(&state.pool).await?;
    let tunnel = if row.tunnel_enabled && row.tunnel_replicas > 0 {
        if let Some(tunnel_id) = cf_settings.tunnel_id.clone() {
            if let Ok(tunnel_token) = cf::tunnel_token(&state, &cf_settings) {
                let image = crate::tunnel::effective_image(&state)
                    .await
                    .unwrap_or_else(|_| state.config.cloudflared_image.clone());
                Some(ClusterJoinTunnel {
                    tunnel_id,
                    tunnel_token,
                    cloudflared_image: image,
                    replicas: row.tunnel_replicas,
                })
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let version = dymini_panel_core::VERSION.to_owned();
    let panel_image = state
        .local_driver
        .container_snapshot(&state.config.self_container)
        .await
        .ok()
        .flatten()
        .map(|s| s.image)
        .filter(|img| !img.is_empty())
        .unwrap_or_else(|| format!("ghcr.io/dymini/panel:{version}"));
    let cache_image = state
        .local_driver
        .container_snapshot(dymini_panel_core::CACHE_CONTAINER)
        .await
        .ok()
        .flatten()
        .map(|s| s.image)
        .filter(|img| !img.is_empty())
        .unwrap_or_else(|| format!("ghcr.io/dymini/panel-cache:{version}"));
    let edge_image = std::env::var("DYMINI_PANEL_EDGE_IMAGE").unwrap_or_default();

    audit::record(
        &state.pool,
        None,
        "cluster.primary.join",
        "server",
        Some(&row.id.to_string()),
        json!({ "hostname": hostname, "database_mode": stored.database_mode }),
        Some(&ip),
    )
    .await;

    Ok(Json(ClusterJoinResponse {
        node_id: row.id,
        node_name: row.name,
        master_key_hex: hex::encode(state.config.master_key()),
        database_mode: stored.database_mode,
        database_url,
        bridge_token,
        bridge_upstream,
        bridge_url_explicit: stored.bridge_url.is_some(),
        public_url: panel,
        cookie_secure: state.config.cookie_secure,
        close_ports: stored.close_ports,
        peer_url: row.peer_url,
        panel_version: version,
        panel_image,
        cache_image,
        edge_image,
        tunnel,
    }))
}

/// Authenticated WebSocket byte-pipe to PostgreSQL for secondary primary nodes
/// running in `bridge` database mode (zero inbound Postgres ports required).
async fn db_tunnel(
    State(state): State<AppState>,
    auth::OptionalPeer(peer): auth::OptionalPeer,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    if state.config.db_bridge_mode {
        // Refuse on bridged nodes so Cloudflare Tunnel round-robin never loops back.
        let mut resp = ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_db_host",
            "this primary node uses a database bridge and does not host PostgreSQL directly",
        )
        .into_response();
        resp.headers_mut()
            .insert("x-dymini-not-db-host", HeaderValue::from_static("1"));
        return resp;
    }
    let ip = auth::client_ip(&headers, peer, &state.config.trusted_proxies);
    if state
        .login_limiter
        .check_key(&format!("cluster-db-tunnel:{ip}"))
        .is_err()
    {
        return ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many database tunnel connection attempts",
        )
        .into_response();
    }
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            raw.strip_prefix("Bearer ")
                .or_else(|| raw.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|v| v.starts_with("pnode_") && v.len() <= 200);
    let Some(token) = token else {
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid primary cluster node token is required",
        )
        .into_response();
    };
    let hash = auth::sha256_hex(token);
    let node_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM servers WHERE kind IN ('local', 'primary') AND cluster_token_hash = $1",
    )
    .bind(&hash)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    let Some(node_id) = node_id else {
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "cluster node token is unknown or revoked",
        )
        .into_response();
    };
    let Ok((pg_host, pg_port)) =
        crate::cluster::parse_postgres_host_port(&state.config.database_url)
    else {
        return ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_database_url",
            "could not resolve local PostgreSQL target",
        )
        .into_response();
    };
    let Ok(upgrade) = upgrade else {
        return ApiError::new(
            StatusCode::UPGRADE_REQUIRED,
            "upgrade_required",
            "WebSocket upgrade is required for db-tunnel",
        )
        .into_response();
    };
    tracing::debug!(%node_id, %pg_host, pg_port, "accepted primary db-tunnel connection");
    upgrade.on_upgrade(move |socket| pipe_to_postgres(socket, pg_host, pg_port))
}

/// Authenticated WebSocket byte-pipe to a managed HA database's primary container on this node.
/// Peer primary nodes use this endpoint to stream replication over Cloudflare Tunnel with zero open ports.
async fn service_db_tunnel(
    State(state): State<AppState>,
    auth::OptionalPeer(peer): auth::OptionalPeer,
    headers: HeaderMap,
    Path(service_id): Path<Uuid>,
    upgrade: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let ip = auth::client_ip(&headers, peer, &state.config.trusted_proxies);
    if state
        .login_limiter
        .check_key(&format!("cluster-service-db-tunnel:{ip}"))
        .is_err()
    {
        return ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many service database tunnel connection attempts",
        )
        .into_response();
    }
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            raw.strip_prefix("Bearer ")
                .or_else(|| raw.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|v| v.starts_with("pnode_") && v.len() <= 200);
    let Some(token) = token else {
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a valid primary cluster node token is required",
        )
        .into_response();
    };
    let hash = auth::sha256_hex(token);
    let node_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM servers WHERE kind IN ('local', 'primary') AND cluster_token_hash = $1",
    )
    .bind(&hash)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    let Some(node_id) = node_id else {
        return ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "cluster node token is unknown or revoked",
        )
        .into_response();
    };

    #[derive(sqlx::FromRow)]
    struct TargetRow {
        ha_enabled: bool,
        primary_server_id: Uuid,
        spec: Value,
    }
    let target: Option<TargetRow> = sqlx::query_as(
        "SELECT ha_enabled, COALESCE(ha_primary_server_id, server_id) AS primary_server_id, spec \
         FROM services WHERE id = $1 AND kind = 'database'",
    )
    .bind(service_id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    let Some(target) = target else {
        return not_found("database service not found").into_response();
    };
    if !target.ha_enabled {
        return conflict(
            "ha_not_enabled",
            "parallel HA is not enabled on this database",
        )
        .into_response();
    }
    let self_id = state.self_server_id().await.ok().flatten();
    if self_id != Some(target.primary_server_id) {
        let mut resp = ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_db_host",
            "this primary node does not host the active primary for this database",
        )
        .into_response();
        resp.headers_mut()
            .insert("x-dymini-not-db-host", HeaderValue::from_static("1"));
        return resp;
    }

    let container = target
        .spec
        .get("container")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let port = target
        .spec
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(5432);
    if container.is_empty() {
        return ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_database_spec",
            "database container name is missing",
        )
        .into_response();
    }
    let active_host = if state
        .local_driver
        .container_running(&container)
        .await
        .unwrap_or(false)
    {
        container
    } else {
        dymini_panel_core::ha_replica_container_name(&container)
    };
    let Ok(upgrade) = upgrade else {
        return ApiError::new(
            StatusCode::UPGRADE_REQUIRED,
            "upgrade_required",
            "WebSocket upgrade is required for service-db-tunnel",
        )
        .into_response();
    };
    tracing::debug!(%node_id, %service_id, %active_host, port, "accepted HA database tunnel connection");
    upgrade.on_upgrade(move |socket| pipe_to_postgres(socket, active_host, port))
}

async fn pipe_to_postgres(socket: WebSocket, pg_host: String, pg_port: u16) {
    let tcp = match TcpStream::connect((pg_host.as_str(), pg_port)).await {
        Ok(tcp) => tcp,
        Err(error) => {
            tracing::warn!(%pg_host, pg_port, %error, "db-tunnel could not reach PostgreSQL");
            return;
        }
    };
    let _ = tcp.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let (mut sink, mut incoming) = socket.split();
    let mut buf = [0u8; 16 * 1024];
    loop {
        tokio::select! {
            message = incoming.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    if tcp_write.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            read = tcp_read.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sink
                        .send(Message::Binary(Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            },
        }
    }
}

async fn install_primary_script() -> Response {
    (
        [(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
        INSTALL_PRIMARY_SCRIPT,
    )
        .into_response()
}

// ------------------------------------------------ Active-active service replication

async fn build_service_replication_view(
    state: &AppState,
    service_id: Uuid,
) -> Result<ServiceReplicationView, ApiError> {
    #[derive(sqlx::FromRow)]
    struct SvcMeta {
        kind: String,
        server_kind: String,
        cluster_replicated: bool,
    }
    let meta: Option<SvcMeta> = sqlx::query_as(
        "SELECT s.kind, sv.kind AS server_kind, s.cluster_replicated \
         FROM services s JOIN servers sv ON sv.id = s.server_id \
         WHERE s.id = $1",
    )
    .bind(service_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let Some(meta) = meta else {
        return Err(not_found("service not found"));
    };
    let reason = if meta.kind != "application" {
        Some("Active-active primary replication is supported for application services.".into())
    } else if !crate::nodes::is_primary_kind(&meta.server_kind) {
        Some(
            "Move this service to a primary node to enable active-active primary replication."
                .into(),
        )
    } else {
        None
    };

    #[derive(sqlx::FromRow)]
    struct NodeRow {
        server_id: Uuid,
        server_name: String,
        server_status: String,
        container_name: Option<String>,
        image_ref: Option<String>,
        generation: Option<i32>,
        state: Option<String>,
        last_error: Option<String>,
        updated_at: Option<DateTime<Utc>>,
    }
    let rows: Vec<NodeRow> = sqlx::query_as(
        "SELECT sv.id AS server_id, sv.name AS server_name, sv.status AS server_status, \
                snc.container_name, snc.image_ref, snc.generation, snc.state, \
                snc.last_error, snc.updated_at \
         FROM servers sv \
         LEFT JOIN service_node_containers snc \
           ON snc.server_id = sv.id AND snc.service_id = $1 \
         WHERE sv.kind IN ('local', 'primary') \
         ORDER BY (sv.kind = 'local') DESC, sv.created_at",
    )
    .bind(service_id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let nodes = rows
        .into_iter()
        .map(|r| ServiceNodeStatus {
            server_id: r.server_id,
            server_name: r.server_name,
            server_status: r.server_status,
            container_name: r.container_name,
            image_ref: r.image_ref,
            generation: r.generation,
            state: r.state.unwrap_or_else(|| {
                if meta.cluster_replicated {
                    "pending".into()
                } else {
                    "inactive".into()
                }
            }),
            last_error: r.last_error,
            updated_at: r.updated_at,
        })
        .collect();
    Ok(ServiceReplicationView {
        service_id,
        cluster_replicated: meta.cluster_replicated,
        eligible: reason.is_none(),
        reason,
        nodes,
    })
}

async fn get_service_replication(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(service_id): Path<Uuid>,
) -> Result<Json<ServiceReplicationView>, ApiError> {
    build_service_replication_view(&state, service_id)
        .await
        .map(Json)
}

async fn update_service_replication(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(service_id): Path<Uuid>,
    Json(body): Json<UpdateServiceReplication>,
) -> Result<Json<ServiceReplicationView>, ApiError> {
    auth.require_write()?;
    let current = build_service_replication_view(&state, service_id).await?;
    if body.cluster_replicated && !current.eligible {
        return Err(bad(
            "replication_ineligible",
            current
                .reason
                .unwrap_or_else(|| "this service cannot be replicated across primary nodes".into()),
        ));
    }
    sqlx::query("UPDATE services SET cluster_replicated = $2, updated_at = now() WHERE id = $1")
        .bind(service_id)
        .bind(body.cluster_replicated)
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    audit::record(
        &state.pool,
        Some(auth.id),
        "service.replication",
        "service",
        Some(&service_id.to_string()),
        json!({ "cluster_replicated": body.cluster_replicated }),
        None,
    )
    .await;
    build_service_replication_view(&state, service_id)
        .await
        .map(Json)
}

// ------------------------------------------------ Parallel database HA

async fn build_database_ha_view(
    state: &AppState,
    service_id: Uuid,
) -> Result<DatabaseHaView, ApiError> {
    #[derive(sqlx::FromRow)]
    struct DbMeta {
        kind: String,
        server_id: Uuid,
        server_kind: String,
        spec: Value,
        ha_enabled: bool,
        ha_opt_out: bool,
        ha_mode: String,
        ha_transition_state: String,
        ha_last_error: Option<String>,
        ha_transition_started_at: Option<DateTime<Utc>>,
        ha_rolled_back_at: Option<DateTime<Utc>>,
        ha_primary_server_id: Option<Uuid>,
    }
    let meta: Option<DbMeta> = sqlx::query_as(
        "SELECT s.kind, s.server_id, sv.kind AS server_kind, s.spec, \
                s.ha_enabled, s.ha_opt_out, s.ha_mode, s.ha_transition_state, \
                s.ha_last_error, s.ha_transition_started_at, s.ha_rolled_back_at, \
                s.ha_primary_server_id \
         FROM services s JOIN servers sv ON sv.id = s.server_id \
         WHERE s.id = $1",
    )
    .bind(service_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let Some(meta) = meta else {
        return Err(not_found("service not found"));
    };
    let engine = meta
        .spec
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let container = meta
        .spec
        .get("container")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let reason = crate::database_ha::eligibility_reason(&meta.kind, &meta.server_kind, &meta.spec);
    let primary_server_id = Some(meta.ha_primary_server_id.unwrap_or(meta.server_id));
    let read_replica_host = (meta.ha_enabled && !container.is_empty())
        .then(|| dymini_panel_core::ha_replica_container_name(&container));

    #[derive(sqlx::FromRow)]
    struct NodeRow {
        server_id: Uuid,
        server_name: String,
        server_status: String,
        role: Option<String>,
        container_name: Option<String>,
        state: Option<String>,
        replication_lag_bytes: Option<i64>,
        replication_lag_seconds: Option<f64>,
        wal_lsn: Option<String>,
        last_sync_at: Option<DateTime<Utc>>,
        last_error: Option<String>,
        updated_at: Option<DateTime<Utc>>,
    }
    let rows: Vec<NodeRow> = sqlx::query_as(
        "SELECT sv.id AS server_id, sv.name AS server_name, sv.status AS server_status, \
                n.role, n.container_name, n.state, n.replication_lag_bytes, \
                n.replication_lag_seconds, n.wal_lsn, n.last_sync_at, n.last_error, n.updated_at \
         FROM servers sv \
         LEFT JOIN database_ha_nodes n \
           ON n.server_id = sv.id AND n.service_id = $1 \
         WHERE sv.kind IN ('local', 'primary') \
         ORDER BY (sv.id = $2) DESC, (sv.kind = 'local') DESC, sv.created_at",
    )
    .bind(service_id)
    .bind(primary_server_id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;

    let nodes = rows
        .into_iter()
        .map(|r| {
            let is_primary = Some(r.server_id) == primary_server_id;
            let role = r.role.unwrap_or_else(|| {
                if is_primary {
                    "primary".into()
                } else {
                    "standby".into()
                }
            });
            let state = if !meta.ha_enabled {
                if is_primary {
                    "primary".into()
                } else {
                    "inactive".into()
                }
            } else {
                r.state.unwrap_or_else(|| {
                    if is_primary {
                        "primary".into()
                    } else {
                        "pending".into()
                    }
                })
            };
            DatabaseHaNodeStatus {
                server_id: r.server_id,
                server_name: r.server_name,
                server_status: r.server_status,
                role,
                container_name: r.container_name,
                state,
                replication_lag_bytes: r.replication_lag_bytes,
                replication_lag_seconds: r.replication_lag_seconds,
                wal_lsn: r.wal_lsn,
                last_sync_at: r.last_sync_at,
                last_error: r.last_error,
                updated_at: r.updated_at,
            }
        })
        .collect();

    Ok(DatabaseHaView {
        service_id,
        engine,
        ha_enabled: meta.ha_enabled,
        ha_opt_out: meta.ha_opt_out,
        ha_mode: meta.ha_mode,
        ha_transition_state: meta.ha_transition_state,
        ha_last_error: meta.ha_last_error,
        ha_transition_started_at: meta.ha_transition_started_at,
        ha_rolled_back_at: meta.ha_rolled_back_at,
        eligible: reason.is_none(),
        reason,
        primary_server_id,
        read_replica_host,
        nodes,
    })
}

async fn get_database_ha(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(service_id): Path<Uuid>,
) -> Result<Json<DatabaseHaView>, ApiError> {
    build_database_ha_view(&state, service_id).await.map(Json)
}

async fn update_database_ha(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(service_id): Path<Uuid>,
    Json(body): Json<UpdateDatabaseHa>,
) -> Result<Json<DatabaseHaView>, ApiError> {
    auth.require_write()?;
    if body.ha_enabled {
        crate::database_ha::enable_ha(&state, service_id, "manual", Some(auth.id), Some("manual"))
            .await?;
    } else {
        crate::database_ha::disable_ha(&state, service_id, Some(auth.id)).await?;
    }
    build_database_ha_view(&state, service_id).await.map(Json)
}

async fn promote_database_ha(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(service_id): Path<Uuid>,
    Json(body): Json<PromoteDatabaseHa>,
) -> Result<Json<DatabaseHaView>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    crate::database_ha::promote_standby(
        &state,
        service_id,
        body.target_server_id,
        Some(auth.id),
        false,
    )
    .await?;
    build_database_ha_view(&state, service_id).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_database_url_host_for_bridge() {
        let rewritten = rewrite_database_url_for_bridge(
            "postgres://user:secret@dymini-panel-postgres:5432/dymini",
        )
        .unwrap();
        assert_eq!(
            rewritten,
            "postgres://user:secret@dymini-panel-db-bridge:5432/dymini"
        );
    }

    #[test]
    fn primary_join_command_uses_mcp_prefix() {
        let cmd = primary_join_command("https://panel.example.com", "pjoin_abc");
        assert_eq!(
            cmd,
            "curl -fsSL https://panel.example.com/mcp/install-primary.sh | sudo sh -s -- --server https://panel.example.com --token pjoin_abc"
        );
    }
}
