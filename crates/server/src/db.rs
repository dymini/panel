//! PostgreSQL connection helpers.
//!
//! Row-shaped reads use `sqlx::query!` so column types are checked at compile
//! time. Partition maintenance stays on `sqlx::query` because the statement is
//! a function call rather than a stable row shape.

use anyhow::Context;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

use crate::Config;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Highest schema migration this binary carries.
pub fn known_migration() -> i64 {
    MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0)
}

pub async fn connect(config: &Config) -> anyhow::Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(20)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(&config.database_url)
        .await
        .context("connect to postgres")
}

pub struct PanelSettingsRow {
    pub github_repo: String,
    pub update_channel: String,
    pub auto_update: bool,
}

pub async fn load_panel_settings(pool: &PgPool) -> anyhow::Result<PanelSettingsRow> {
    let row = sqlx::query!(
        r#"
        SELECT github_repo, update_channel, auto_update
        FROM panel_settings
        WHERE id = TRUE
        "#
    )
    .fetch_one(pool)
    .await
    .context("load panel settings")?;
    Ok(PanelSettingsRow {
        github_repo: row.github_repo,
        update_channel: row.update_channel,
        auto_update: row.auto_update,
    })
}

pub async fn database_reachable(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query!("SELECT 1 AS ok").fetch_one(pool).await?;
    Ok(())
}

/// Create today's and tomorrow's partitions when they are not already present.
pub async fn ensure_partitions(pool: &PgPool) -> Result<(), sqlx::Error> {
    for parent in ["log_entries", "metrics_samples", "metrics_rollups"] {
        for offset in [0_i32, 1] {
            sqlx::query(
                "SELECT dymini_panel_ensure_daily_partition($1, (CURRENT_DATE + $2 * INTERVAL '1 day')::date)",
            )
            .bind(parent)
            .bind(offset)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

/// Deployments and services interrupted by a restart cannot still be in progress.
/// In a multi-primary cluster, only recover work owned by `self_server_id` when
/// another primary node is actively online so a peer restart never aborts live jobs.
pub async fn recover_interrupted(
    pool: &PgPool,
    self_server_id: Option<uuid::Uuid>,
) -> Result<(), sqlx::Error> {
    let other_primary_online: bool = match self_server_id {
        Some(self_id) => {
            sqlx::query_scalar(
                "SELECT EXISTS( \
                    SELECT 1 FROM servers \
                    WHERE kind IN ('local', 'primary') \
                      AND id <> $1 \
                      AND status = 'online' \
                      AND last_heartbeat_at > now() - INTERVAL '45 seconds' \
                )",
            )
            .bind(self_id)
            .fetch_one(pool)
            .await?
        }
        None => false,
    };
    if !other_primary_online {
        sqlx::query("UPDATE plugin_installs SET status='failed', last_error='interrupted by process restart; inspect the stack image and deployment before retrying', updated_at=now() WHERE status IN ('updating','installing')")
            .execute(pool).await?;
        sqlx::query("UPDATE build_queue SET status = 'failed' WHERE status = 'running'")
            .execute(pool)
            .await?;
        sqlx::query(
            "UPDATE backup_runs \
             SET status = 'failed', \
                 error = 'interrupted by process restart', \
                 finished_at = COALESCE(finished_at, now()) \
             WHERE status IN ('queued', 'running')",
        )
        .execute(pool)
        .await?;
    }
    if other_primary_online {
        if let Some(self_id) = self_server_id {
            sqlx::query(
                "UPDATE deployments d \
                 SET status = 'failed', \
                     error = 'interrupted by process restart', \
                     finished_at = COALESCE(finished_at, now()) \
                 FROM services s \
                 WHERE d.service_id = s.id AND s.server_id = $1 AND d.status = 'running'",
            )
            .bind(self_id)
            .execute(pool)
            .await?;
            sqlx::query(
                "UPDATE services \
                 SET status = 'failed', updated_at = now() \
                 WHERE server_id = $1 AND status IN ('deploying', 'building')",
            )
            .bind(self_id)
            .execute(pool)
            .await?;
        }
    } else {
        sqlx::query(
            "UPDATE deployments \
             SET status = 'failed', \
                 error = 'interrupted by process restart', \
                 finished_at = COALESCE(finished_at, now()) \
             WHERE status = 'running'",
        )
        .execute(pool)
        .await?;
        sqlx::query(
            "UPDATE services \
             SET status = 'failed', updated_at = now() \
             WHERE status IN ('deploying', 'building')",
        )
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Insert the panel host the first time the control plane starts, or validate an
/// explicit `DYMINI_PANEL_NODE_ID` for a joined primary node.
pub async fn ensure_self_server(
    pool: &PgPool,
    configured_node_id: Option<uuid::Uuid>,
) -> anyhow::Result<uuid::Uuid> {
    if let Some(node_id) = configured_node_id {
        let found: Option<uuid::Uuid> = sqlx::query_scalar(
            "SELECT id FROM servers WHERE id = $1 AND kind IN ('local', 'primary')",
        )
        .bind(node_id)
        .fetch_optional(pool)
        .await?;
        return found.ok_or_else(|| {
            anyhow::anyhow!(
                "DYMINI_PANEL_NODE_ID {node_id} does not match an active primary server row"
            )
        });
    }
    ensure_local_server(pool).await?;
    let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM servers WHERE kind = 'local' LIMIT 1")
        .fetch_one(pool)
        .await?;
    Ok(id)
}

/// Insert the panel host the first time the control plane starts.
pub async fn ensure_local_server(pool: &PgPool) -> Result<(), sqlx::Error> {
    let count =
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "count!" FROM servers WHERE kind = 'local'"#)
            .fetch_one(pool)
            .await?;
    if count == 0 {
        sqlx::query!(
            r#"
            INSERT INTO servers (name, kind, status, description)
            VALUES ('local', 'local', 'unknown', 'This machine')
            "#
        )
        .execute(pool)
        .await?;
    }
    Ok(())
}
