//! Database inventory and recent samples for the dashboard and agents.

use axum::{extract::State, routing::get, Json, Router};
use chrono::{DateTime, Utc};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{auth::AuthUser, error::ApiError, state::AppState};

#[derive(Serialize, sqlx::FromRow, ToSchema)]
pub struct DatabaseInventoryEntry {
    /// Console and metric history ID, for both standalone and attached databases.
    pub id: Uuid,
    pub name: String,
    pub engine: String,
    /// standalone, compose, or extracted.
    pub source: String,
    pub status: String,
    pub project: String,
    pub environment: String,
    pub server: String,
    /// The source stack for a database still managed by Compose.
    pub stack_id: Option<Uuid>,
    pub stack: Option<String>,
    /// Latest database sample within the last two minutes.
    pub sampled_at: Option<DateTime<Utc>>,
    pub connections: Option<f64>,
    pub operations_per_second: Option<f64>,
    pub size_bytes: Option<f64>,
    pub memory_bytes: Option<f64>,
    pub cache_hit_ratio: Option<f64>,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/v1/databases", get(list))
}

async fn list(
    State(state): State<AppState>,
    _auth: AuthUser,
) -> Result<Json<Vec<DatabaseInventoryEntry>>, ApiError> {
    let entries = sqlx::query_as::<_, DatabaseInventoryEntry>(
        r#"
        WITH inventory AS (
            SELECT s.id, s.name, s.spec->>'engine' AS engine,
                   CASE WHEN s.spec->>'adopted' = 'true' THEN 'extracted' ELSE 'standalone' END AS source,
                   s.status, s.environment_id, s.server_id, NULL::uuid AS stack_id, NULL::text AS stack
            FROM services s
            WHERE s.kind = 'database'
            UNION ALL
            SELECT db.id, db.service_name, db.engine, 'compose', s.status,
                   s.environment_id, s.server_id, s.id, s.name
            FROM compose_databases db
            JOIN services s ON s.id = db.stack_id
            WHERE EXISTS (
                SELECT 1 FROM jsonb_array_elements(COALESCE(s.spec->'services', '[]')) AS component
                WHERE component->>'name' = db.service_name
            )
        )
        SELECT i.id, i.name, COALESCE(i.engine, '') AS engine, i.source,
               CASE WHEN i.source = 'compose' AND i.status = 'running' AND samples.sampled_at IS NULL
                    THEN 'unknown' ELSE i.status END AS status,
               p.name AS project, e.name AS environment, s.name AS server, i.stack_id, i.stack,
               samples.sampled_at, samples.connections, samples.operations_per_second,
               samples.size_bytes, samples.memory_bytes, samples.cache_hit_ratio
        FROM inventory i
        JOIN environments e ON i.environment_id = e.id
        JOIN projects p ON p.id = e.project_id
        JOIN servers s ON s.id = i.server_id
        LEFT JOIN LATERAL (
            SELECT max(sampled_at) AS sampled_at,
                   max(value) FILTER (WHERE metric = 'db_connections') AS connections,
                   max(value) FILTER (WHERE metric = 'db_ops_per_sec') AS operations_per_second,
                   max(value) FILTER (WHERE metric = 'db_size_bytes') AS size_bytes,
                   max(value) FILTER (WHERE metric = 'db_memory_bytes') AS memory_bytes,
                   max(value) FILTER (WHERE metric = 'db_cache_hit_ratio') AS cache_hit_ratio
            FROM (
                SELECT DISTINCT ON (metric) metric, value, sampled_at
                FROM metrics_samples
                WHERE service_id = i.id AND server_id = i.server_id AND source = 'database'
                  AND sampled_at >= now() - interval '2 minutes'
                  AND metric IN ('db_connections', 'db_ops_per_sec', 'db_size_bytes',
                                 'db_memory_bytes', 'db_cache_hit_ratio')
                ORDER BY metric, sampled_at DESC
            ) AS recent
        ) samples ON i.status = 'running'
        ORDER BY lower(p.name), lower(e.name), lower(i.name), i.id
        "#,
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    Ok(Json(entries))
}
