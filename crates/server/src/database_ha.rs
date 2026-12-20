//! Automatic parallel high-availability (HA) database replication across primary nodes.
//!
//! When a new primary node successfully joins and comes online (`>= 2` online primary nodes),
//! the cluster leader automatically converts eligible standalone managed databases
//! (PostgreSQL, MySQL, MariaDB, Redis) into parallel HA mode if `panel_settings.auto_database_ha`
//! is enabled.
//!
//! Each peer primary node reconciles:
//! 1. An authenticated TCP-over-WebSocket bridge (`dymini-panel-dbha-bridge-<short>`)
//!    tunnelling to the database's active primary node over `/mcp/api/v1/cluster/service-db-tunnel/{id}`.
//! 2. A local parallel standby container (`<container>-replica`) with its own Docker volume
//!    streaming continuously from the primary, plus live replication lag probes.
//! 3. Clean manual (or opt-in automatic) standby promotion to primary on failover.

use std::time::Duration;

use dymini_panel_core::{
    ha_bridge_container_name, ha_replica_container_name, ha_replica_volume_name,
    mysql_replica_server_id, parse_mysql_replica_status, parse_postgres_standby_status,
    parse_redis_replication_info, ContainerSpec, DatabaseHaLag, Engine, ExecOutput, ExecSpec,
    NodeDriver, VolumeMount, HA_REPLICATION_USER, PROXY_NETWORK,
};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::audit;
use crate::error::ApiError;
use crate::routes::catalog::{bad, conflict, core_error, not_found};
use crate::routes::databases::{generate_password, load_database, DatabaseInfo};
use crate::state::AppState;

const BRIDGE_TOKEN_HOST_PATH: &str = "/etc/dymini-panel/bridge.token";
const BRIDGE_TOKEN_CONTAINER_PATH: &str = "/etc/dymini-panel/bridge.token";
/// Maximum seconds an HA conversion may stay in `converting` before automatically rolling back to standalone.
pub const HA_CONVERSION_TIMEOUT_SECS: i64 = 180;

/// Execute a command inside a local container with environment variables (keeping secrets out of argv).
async fn exec_with_env(
    state: &AppState,
    container: &str,
    command: Vec<String>,
    env: Vec<(String, String)>,
    timeout: Duration,
) -> Result<ExecOutput, String> {
    let spec = ExecSpec {
        command,
        env,
        user: None,
    };
    let empty_stdin = Box::pin(futures_util::stream::empty());
    tokio::time::timeout(
        timeout,
        state.local_driver.exec_write(container, spec, empty_stdin),
    )
    .await
    .map_err(|_| "command timed out".to_owned())?
    .map_err(|e| e.to_string())
}

/// Return `None` when a service is eligible for parallel database HA, or a user-facing reason otherwise.
pub fn eligibility_reason(kind: &str, server_kind: &str, spec: &Value) -> Option<String> {
    if kind != "database" {
        return Some(
            "Parallel database HA is only supported for managed database services.".into(),
        );
    }
    if !crate::nodes::is_primary_kind(server_kind) {
        return Some(
            "Move this database to a primary cluster node to enable parallel HA replication."
                .into(),
        );
    }
    let engine_str = spec.get("engine").and_then(Value::as_str).unwrap_or("");
    match Engine::parse(engine_str) {
        Ok(engine) if engine.supports_parallel_ha() => None,
        Ok(_) => Some(
            "Automatic parallel HA replication is supported for PostgreSQL, MySQL, MariaDB, and Redis."
                .into(),
        ),
        Err(_) => Some("Unknown database engine.".into()),
    }
}

/// Ensure the database has an encrypted dedicated replication secret and return it in plaintext.
pub async fn ensure_replication_secret(
    state: &AppState,
    service_id: Uuid,
) -> Result<String, ApiError> {
    let existing: Option<Option<Vec<u8>>> =
        sqlx::query_scalar("SELECT ha_replication_secret_enc FROM services WHERE id = $1")
            .bind(service_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(ApiError::database)?;
    let Some(existing) = existing else {
        return Err(not_found("service not found"));
    };
    if let Some(enc) = existing {
        let bytes = state.cipher.decrypt(&enc).map_err(core_error)?;
        return String::from_utf8(bytes)
            .map_err(|_| bad("crypto_error", "stored HA replication secret is not UTF-8"));
    }
    let generated = generate_password();
    let enc = state
        .cipher
        .encrypt(generated.as_bytes())
        .map_err(core_error)?;
    let stored: Vec<u8> = sqlx::query_scalar(
        "UPDATE services \
         SET ha_replication_secret_enc = COALESCE(ha_replication_secret_enc, $2), \
             updated_at = now() \
         WHERE id = $1 \
         RETURNING ha_replication_secret_enc",
    )
    .bind(service_id)
    .bind(&enc)
    .fetch_one(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let bytes = state.cipher.decrypt(&stored).map_err(core_error)?;
    String::from_utf8(bytes)
        .map_err(|_| bad("crypto_error", "stored HA replication secret is not UTF-8"))
}

/// Enable parallel HA on a single database service and seed per-node tracking rows.
pub async fn enable_ha(
    state: &AppState,
    service_id: Uuid,
    mode: &str,
    actor_id: Option<Uuid>,
    trigger: Option<&str>,
) -> Result<(), ApiError> {
    #[derive(sqlx::FromRow)]
    struct SvcCheck {
        kind: String,
        server_id: Uuid,
        server_kind: String,
        spec: Value,
        ha_primary_server_id: Option<Uuid>,
    }
    let svc: Option<SvcCheck> = sqlx::query_as(
        "SELECT s.kind, s.server_id, sv.kind AS server_kind, s.spec, s.ha_primary_server_id \
         FROM services s JOIN servers sv ON sv.id = s.server_id \
         WHERE s.id = $1",
    )
    .bind(service_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let Some(svc) = svc else {
        return Err(not_found("service not found"));
    };
    if let Some(reason) = eligibility_reason(&svc.kind, &svc.server_kind, &svc.spec) {
        return Err(bad("ha_ineligible", reason));
    }

    let _ = ensure_replication_secret(state, service_id).await?;
    let primary_id = svc.ha_primary_server_id.unwrap_or(svc.server_id);
    let container = svc
        .spec
        .get("container")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let replica_container = ha_replica_container_name(&container);
    let bridge_container = ha_bridge_container_name(&service_id.to_string());

    sqlx::query(
        "UPDATE services \
         SET ha_enabled = TRUE, \
             ha_opt_out = FALSE, \
             ha_mode = $2, \
             ha_primary_server_id = $3, \
             ha_transition_state = 'converting', \
             ha_transition_started_at = now(), \
             ha_last_error = NULL, \
             ha_rolled_back_at = NULL, \
             updated_at = now() \
         WHERE id = $1",
    )
    .bind(service_id)
    .bind(mode)
    .bind(primary_id)
    .execute(&state.pool)
    .await
    .map_err(ApiError::database)?;

    let primaries: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM servers WHERE kind IN ('local', 'primary')")
            .fetch_all(&state.pool)
            .await
            .map_err(ApiError::database)?;

    for node_id in primaries {
        let is_primary = node_id == primary_id;
        let role = if is_primary { "primary" } else { "standby" };
        let initial_state = if is_primary { "primary" } else { "pending" };
        let cname = if is_primary {
            container.as_str()
        } else {
            replica_container.as_str()
        };
        let bname = if is_primary {
            None
        } else {
            Some(bridge_container.as_str())
        };
        sqlx::query(
            "INSERT INTO database_ha_nodes (service_id, server_id, role, container_name, bridge_container_name, state, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, now()) \
             ON CONFLICT (service_id, server_id) DO UPDATE SET \
               role = EXCLUDED.role, \
               container_name = EXCLUDED.container_name, \
               bridge_container_name = EXCLUDED.bridge_container_name, \
               state = CASE WHEN database_ha_nodes.state IN ('primary', 'streaming') THEN database_ha_nodes.state ELSE EXCLUDED.state END, \
               updated_at = now()",
        )
        .bind(service_id)
        .bind(node_id)
        .bind(role)
        .bind(cname)
        .bind(bname)
        .bind(initial_state)
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
    }

    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    let action = if mode == "auto" {
        "database.ha.auto_enabled"
    } else {
        "database.ha.enabled"
    };
    let engine = svc
        .spec
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    audit::record(
        &state.pool,
        actor_id,
        action,
        "service",
        Some(&service_id.to_string()),
        json!({
            "mode": mode,
            "engine": engine,
            "primary_server_id": primary_id,
            "trigger": trigger.unwrap_or("manual"),
        }),
        None,
    )
    .await;
    Ok(())
}

/// Disable parallel HA on a database service and mark `ha_opt_out = TRUE` so auto-HA respects it.
pub async fn disable_ha(
    state: &AppState,
    service_id: Uuid,
    actor_id: Option<Uuid>,
) -> Result<(), ApiError> {
    let exists: Option<String> = sqlx::query_scalar("SELECT kind FROM services WHERE id = $1")
        .bind(service_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?;
    let Some(kind) = exists else {
        return Err(not_found("service not found"));
    };
    if kind != "database" {
        return Err(bad("invalid_kind", "this service is not a database"));
    }
    sqlx::query(
        "UPDATE services \
         SET ha_enabled = FALSE, \
             ha_opt_out = TRUE, \
             ha_mode = 'standalone', \
             ha_transition_state = 'idle', \
             ha_transition_started_at = NULL, \
             ha_last_error = NULL, \
             ha_rolled_back_at = NULL, \
             updated_at = now() \
         WHERE id = $1",
    )
    .bind(service_id)
    .execute(&state.pool)
    .await
    .map_err(ApiError::database)?;

    // Keep standby rows in `stopped` state until each peer primary node's reconciler
    // removes its local standby & bridge containers and deletes the row.
    sqlx::query("DELETE FROM database_ha_nodes WHERE service_id = $1 AND role = 'primary'")
        .bind(service_id)
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
    sqlx::query(
        "UPDATE database_ha_nodes \
         SET state = 'stopped', updated_at = now() \
         WHERE service_id = $1 AND role = 'standby'",
    )
    .bind(service_id)
    .execute(&state.pool)
    .await
    .map_err(ApiError::database)?;

    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    audit::record(
        &state.pool,
        actor_id,
        "database.ha.disabled",
        "service",
        Some(&service_id.to_string()),
        json!({ "ha_opt_out": true }),
        None,
    )
    .await;
    Ok(())
}

/// Safely roll a failed or timed-out HA conversion back to single-database standalone mode
/// without touching or restarting the running primary container, recording the exact failure reason.
pub async fn rollback_ha_to_standalone(
    state: &AppState,
    service_id: Uuid,
    reason: &str,
) -> anyhow::Result<()> {
    let trimmed: String = reason.trim().chars().take(500).collect();
    let trimmed = if trimmed.is_empty() {
        "HA conversion failed; automatically rolled back to single-database standalone mode"
            .to_owned()
    } else {
        trimmed
    };

    sqlx::query(
        "UPDATE services \
         SET ha_enabled = FALSE, \
             ha_opt_out = TRUE, \
             ha_mode = 'standalone', \
             ha_transition_state = 'rolled_back', \
             ha_last_error = $2, \
             ha_rolled_back_at = now(), \
             updated_at = now() \
         WHERE id = $1",
    )
    .bind(service_id)
    .bind(&trimmed)
    .execute(&state.pool)
    .await?;

    // Leave standby rows in `stopped` state so peer primary nodes immediately clean up
    // their standby and bridge containers, while the primary container stays untouched.
    sqlx::query("DELETE FROM database_ha_nodes WHERE service_id = $1 AND role = 'primary'")
        .bind(service_id)
        .execute(&state.pool)
        .await?;
    sqlx::query(
        "UPDATE database_ha_nodes \
         SET state = 'stopped', updated_at = now() \
         WHERE service_id = $1 AND role = 'standby'",
    )
    .bind(service_id)
    .execute(&state.pool)
    .await?;

    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    audit::record(
        &state.pool,
        None,
        "database.ha.auto_rollback",
        "service",
        Some(&service_id.to_string()),
        json!({
            "reason": trimmed,
            "rolled_back_to": "standalone",
        }),
        None,
    )
    .await;
    tracing::warn!(
        %service_id,
        reason = %trimmed,
        "HA database conversion failed; automatically rolled back to single-database standalone mode"
    );
    Ok(())
}

/// Evaluate all databases currently in `ha_transition_state = 'converting'`:
/// - Promote to `active` once primary is healthy and at least one standby is `streaming`.
/// - Automatically roll back to standalone single-database mode if primary or any standby
///   reports an error, or if conversion exceeds `HA_CONVERSION_TIMEOUT_SECS`.
pub async fn evaluate_ha_transitions(state: &AppState) -> anyhow::Result<usize> {
    #[derive(sqlx::FromRow)]
    struct ConvertingRow {
        id: Uuid,
        timed_out: bool,
    }
    let converting: Vec<ConvertingRow> = sqlx::query_as(
        "SELECT id, \
                (ha_transition_started_at IS NOT NULL \
                 AND ha_transition_started_at < now() - make_interval(secs => $1)) AS timed_out \
         FROM services \
         WHERE kind = 'database' \
           AND ha_enabled = TRUE \
           AND ha_transition_state = 'converting'",
    )
    .bind(HA_CONVERSION_TIMEOUT_SECS as f64)
    .fetch_all(&state.pool)
    .await?;

    let mut rolled_back = 0usize;
    for row in converting {
        #[derive(sqlx::FromRow)]
        struct NodeStateRow {
            role: String,
            state: String,
            server_name: String,
            last_error: Option<String>,
        }
        let nodes: Vec<NodeStateRow> = sqlx::query_as(
            "SELECT n.role, n.state, sv.name AS server_name, n.last_error \
             FROM database_ha_nodes n \
             JOIN servers sv ON sv.id = n.server_id \
             WHERE n.service_id = $1",
        )
        .bind(row.id)
        .fetch_all(&state.pool)
        .await?;

        // 1. Any primary or standby error triggers immediate automatic rollback to standalone.
        if let Some(failed) = nodes.iter().find(|n| n.state == "error") {
            let detail = failed
                .last_error
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("replication setup failed");
            let reason = format!(
                "{} node '{}' failed during HA conversion: {detail}",
                failed.role, failed.server_name
            );
            rollback_ha_to_standalone(state, row.id, &reason).await?;
            rolled_back += 1;
            continue;
        }

        // 2. If primary is healthy and at least one standby is streaming, mark conversion active!
        let primary_ready = nodes
            .iter()
            .any(|n| n.role == "primary" && n.state == "primary");
        let standby_streaming = nodes
            .iter()
            .any(|n| n.role == "standby" && n.state == "streaming");
        if primary_ready && standby_streaming {
            sqlx::query(
                "UPDATE services \
                 SET ha_transition_state = 'active', ha_last_error = NULL, updated_at = now() \
                 WHERE id = $1",
            )
            .bind(row.id)
            .execute(&state.pool)
            .await?;
            audit::record(
                &state.pool,
                None,
                "database.ha.active",
                "service",
                Some(&row.id.to_string()),
                json!({ "status": "active" }),
                None,
            )
            .await;
            tracing::info!(
                service_id = %row.id,
                "parallel database HA conversion completed and is now active"
            );
            continue;
        }

        // 3. If conversion exceeded timeout without reaching streaming, roll back safely.
        if row.timed_out {
            let reason = format!(
                "HA conversion timed out after {HA_CONVERSION_TIMEOUT_SECS}s without a streaming standby; automatically rolled back to single-database mode"
            );
            rollback_ha_to_standalone(state, row.id, &reason).await?;
            rolled_back += 1;
        }
    }
    Ok(rolled_back)
}

/// Promote a standby primary node to become the new active primary for an HA database.
pub async fn promote_standby(
    state: &AppState,
    service_id: Uuid,
    target_server_id: Uuid,
    actor_id: Option<Uuid>,
    automatic: bool,
) -> Result<(), ApiError> {
    #[derive(sqlx::FromRow)]
    struct SvcHa {
        kind: String,
        ha_enabled: bool,
        ha_primary_server_id: Option<Uuid>,
        server_id: Uuid,
    }
    let svc: Option<SvcHa> = sqlx::query_as(
        "SELECT kind, ha_enabled, ha_primary_server_id, server_id FROM services WHERE id = $1",
    )
    .bind(service_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let Some(svc) = svc else {
        return Err(not_found("service not found"));
    };
    if svc.kind != "database" {
        return Err(bad("invalid_kind", "this service is not a database"));
    }
    if !svc.ha_enabled {
        return Err(conflict(
            "ha_not_enabled",
            "enable parallel HA on this database before promoting a standby",
        ));
    }
    let current_primary = svc.ha_primary_server_id.unwrap_or(svc.server_id);
    if target_server_id == current_primary {
        return Err(conflict(
            "already_primary",
            "the selected node is already the active primary for this database",
        ));
    }
    let target_server: Option<(String, String)> =
        sqlx::query_as("SELECT kind, status FROM servers WHERE id = $1")
            .bind(target_server_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(ApiError::database)?;
    let Some((target_kind, target_status)) = target_server else {
        return Err(not_found("target primary node not found"));
    };
    if !crate::nodes::is_primary_kind(&target_kind) {
        return Err(bad(
            "invalid_target",
            "only primary cluster nodes can be promoted for HA databases",
        ));
    }
    if target_status != "online" {
        return Err(conflict(
            "target_offline",
            "cannot promote an offline primary node",
        ));
    }

    // Refuse to promote a standby that is not actively streaming replicated data.
    let standby_state: Option<(String, String)> = sqlx::query_as(
        "SELECT role, state FROM database_ha_nodes WHERE service_id = $1 AND server_id = $2",
    )
    .bind(service_id)
    .bind(target_server_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    match standby_state {
        Some((role, st)) if role == "standby" && st == "streaming" => {}
        Some((_, st)) => {
            return Err(conflict(
                "standby_not_ready",
                format!(
                    "cannot promote standby while its replication state is '{st}'; wait until it is 'streaming'"
                ),
            ));
        }
        None => {
            return Err(conflict(
                "standby_not_ready",
                "target node has no synced standby replica yet; wait until replication is 'streaming'",
            ));
        }
    }

    let mut tx = state.pool.begin().await.map_err(ApiError::database)?;
    sqlx::query(
        "UPDATE services \
         SET server_id = $2, ha_primary_server_id = $2, updated_at = now() \
         WHERE id = $1",
    )
    .bind(service_id)
    .bind(target_server_id)
    .execute(&mut *tx)
    .await
    .map_err(ApiError::database)?;

    sqlx::query(
        "UPDATE database_ha_nodes \
         SET role = 'standby', state = 'pending', last_error = NULL, updated_at = now() \
         WHERE service_id = $1 AND server_id <> $2",
    )
    .bind(service_id)
    .bind(target_server_id)
    .execute(&mut *tx)
    .await
    .map_err(ApiError::database)?;

    sqlx::query(
        "INSERT INTO database_ha_nodes (service_id, server_id, role, state, last_error, updated_at) \
         VALUES ($1, $2, 'primary', 'promoting', NULL, now()) \
         ON CONFLICT (service_id, server_id) DO UPDATE SET \
           role = 'primary', state = 'promoting', last_error = NULL, updated_at = now()",
    )
    .bind(service_id)
    .bind(target_server_id)
    .execute(&mut *tx)
    .await
    .map_err(ApiError::database)?;
    tx.commit().await.map_err(ApiError::database)?;

    let _ = crate::publish::bump_cluster_route_version(&state.pool).await;
    audit::record(
        &state.pool,
        actor_id,
        "database.ha.promote",
        "service",
        Some(&service_id.to_string()),
        json!({
            "from_server_id": current_primary,
            "to_server_id": target_server_id,
            "automatic": automatic,
        }),
        None,
    )
    .await;

    // If this running process IS the target node, execute local promotion immediately.
    if state.self_server_id().await.ok().flatten() == Some(target_server_id) {
        if let Ok(info) = load_database(state, service_id).await {
            let _ = promote_local_standby(state, &info, target_server_id).await;
        }
    }
    Ok(())
}

/// Automatically convert eligible standalone databases into parallel HA mode when
/// `auto_database_ha` is enabled and at least 2 primary nodes are online.
pub async fn auto_enable_for_cluster(state: &AppState) -> anyhow::Result<usize> {
    let auto_enabled: bool =
        sqlx::query_scalar("SELECT auto_database_ha FROM panel_settings WHERE id = TRUE")
            .fetch_one(&state.pool)
            .await?;
    if !auto_enabled {
        return Ok(0);
    }

    let online_primaries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM servers WHERE kind IN ('local', 'primary') AND status = 'online'",
    )
    .fetch_one(&state.pool)
    .await?;
    if online_primaries < 2 {
        return Ok(0);
    }

    #[derive(sqlx::FromRow)]
    struct CandidateRow {
        id: Uuid,
        kind: String,
        server_kind: String,
        spec: Value,
    }
    let candidates: Vec<CandidateRow> = sqlx::query_as(
        "SELECT s.id, s.kind, sv.kind AS server_kind, s.spec \
         FROM services s \
         JOIN servers sv ON sv.id = s.server_id \
         WHERE s.kind = 'database' \
           AND s.status = 'running' \
           AND s.ha_enabled = FALSE \
           AND s.ha_opt_out = FALSE \
           AND sv.kind IN ('local', 'primary')",
    )
    .fetch_all(&state.pool)
    .await?;

    let mut converted = 0usize;
    for candidate in candidates {
        if eligibility_reason(&candidate.kind, &candidate.server_kind, &candidate.spec).is_some() {
            continue;
        }
        match enable_ha(
            state,
            candidate.id,
            "auto",
            None,
            Some("node_joined_online"),
        )
        .await
        {
            Ok(()) => {
                converted += 1;
                tracing::info!(
                    service_id = %candidate.id,
                    online_primaries,
                    "automatically converted database to parallel HA mode"
                );
            }
            Err(error) => {
                tracing::warn!(
                    service_id = %candidate.id,
                    message = %error.public_message(),
                    "could not auto-enable HA for database"
                );
            }
        }
    }
    Ok(converted)
}

/// Automatically enable HA for a newly created database if the cluster already has `>= 2` online primaries.
pub async fn maybe_auto_enable_new_database(state: &AppState, service_id: Uuid) {
    let auto_enabled: bool =
        sqlx::query_scalar("SELECT auto_database_ha FROM panel_settings WHERE id = TRUE")
            .fetch_one(&state.pool)
            .await
            .unwrap_or(false);
    if !auto_enabled {
        return;
    }
    let online_primaries: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM servers WHERE kind IN ('local', 'primary') AND status = 'online'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    if online_primaries < 2 {
        return;
    }
    if let Err(error) = enable_ha(state, service_id, "auto", None, Some("database_created")).await {
        tracing::debug!(
            %service_id,
            message = %error.public_message(),
            "new database was not auto-converted to HA"
        );
    }
}

/// Optional automatic failover when `auto_database_ha_failover = TRUE` and an active primary goes offline.
async fn maybe_auto_failover(state: &AppState) -> anyhow::Result<()> {
    let auto_failover: bool =
        sqlx::query_scalar("SELECT auto_database_ha_failover FROM panel_settings WHERE id = TRUE")
            .fetch_one(&state.pool)
            .await?;
    if !auto_failover {
        return Ok(());
    }
    let orphaned_services: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT s.id, COALESCE(s.ha_primary_server_id, s.server_id) AS primary_id \
         FROM services s \
         JOIN servers sv ON sv.id = COALESCE(s.ha_primary_server_id, s.server_id) \
         WHERE s.kind = 'database' \
           AND s.ha_enabled = TRUE \
           AND s.status = 'running' \
           AND sv.status = 'offline'",
    )
    .fetch_all(&state.pool)
    .await?;

    for (service_id, _offline_primary) in orphaned_services {
        // Pick the healthiest online streaming standby with the lowest replication lag.
        let best_standby: Option<Uuid> = sqlx::query_scalar(
            "SELECT n.server_id \
             FROM database_ha_nodes n \
             JOIN servers sv ON sv.id = n.server_id \
             WHERE n.service_id = $1 \
               AND n.role = 'standby' \
               AND n.state = 'streaming' \
               AND sv.kind IN ('local', 'primary') \
               AND sv.status = 'online' \
             ORDER BY COALESCE(n.replication_lag_bytes, 0) ASC, \
                      COALESCE(n.replication_lag_seconds, 0) ASC, \
                      n.last_sync_at DESC NULLS LAST \
             LIMIT 1",
        )
        .bind(service_id)
        .fetch_optional(&state.pool)
        .await?;

        if let Some(target_id) = best_standby {
            if let Err(error) = promote_standby(state, service_id, target_id, None, true).await {
                tracing::warn!(
                    %service_id,
                    %target_id,
                    message = %error.public_message(),
                    "automatic database HA failover failed"
                );
            } else {
                tracing::info!(
                    %service_id,
                    %target_id,
                    "automatically promoted standby database after primary went offline"
                );
            }
        }
    }
    Ok(())
}

/// Reconcile all HA-enabled databases on this primary node.
pub async fn reconcile_ha_databases(state: &AppState, self_id: Uuid) -> anyhow::Result<()> {
    if state.is_cluster_leader() {
        if let Err(error) = auto_enable_for_cluster(state).await {
            tracing::debug!(%error, "auto database HA check failed");
        }
        if let Err(error) = evaluate_ha_transitions(state).await {
            tracing::debug!(%error, "HA database transition evaluation failed");
        }
        if let Err(error) = maybe_auto_failover(state).await {
            tracing::debug!(%error, "auto database HA failover check failed");
        }
    }

    #[derive(sqlx::FromRow)]
    struct HaServiceRow {
        id: Uuid,
        primary_server_id: Uuid,
    }
    let ha_services: Vec<HaServiceRow> = sqlx::query_as(
        "SELECT id, COALESCE(ha_primary_server_id, server_id) AS primary_server_id \
         FROM services \
         WHERE kind = 'database' \
           AND ha_enabled = TRUE \
           AND status = 'running'",
    )
    .fetch_all(&state.pool)
    .await?;

    for row in ha_services {
        let Ok(info) = load_database(state, row.id).await else {
            continue;
        };
        if !info.engine.supports_parallel_ha() {
            continue;
        }
        if row.primary_server_id == self_id {
            if let Err(error) = reconcile_primary_node(state, &info, self_id).await {
                tracing::warn!(
                    service_id = %row.id,
                    %error,
                    "could not reconcile HA primary database"
                );
            }
        } else if let Err(error) = reconcile_standby_node(state, &info, self_id).await {
            tracing::warn!(
                service_id = %row.id,
                %error,
                "could not reconcile HA standby database"
            );
            record_ha_node_error(
                &state.pool,
                row.id,
                self_id,
                "standby",
                &ha_replica_container_name(&info.container),
                Some(&ha_bridge_container_name(&row.id.to_string())),
                &error.to_string(),
            )
            .await;
        }
    }

    cleanup_disabled_standbys(state, self_id).await;
    Ok(())
}

async fn reconcile_primary_node(
    state: &AppState,
    info: &DatabaseInfo,
    self_id: Uuid,
) -> anyhow::Result<()> {
    let current_state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM database_ha_nodes WHERE service_id = $1 AND server_id = $2",
    )
    .bind(info.service_id)
    .bind(self_id)
    .fetch_optional(&state.pool)
    .await?;

    if current_state.as_deref() == Some("promoting") {
        promote_local_standby(state, info, self_id).await?;
        return Ok(());
    }

    let active_container = if state
        .local_driver
        .container_running(&info.container)
        .await
        .unwrap_or(false)
    {
        info.container.clone()
    } else {
        let replica = ha_replica_container_name(&info.container);
        if state
            .local_driver
            .container_running(&replica)
            .await
            .unwrap_or(false)
        {
            replica
        } else {
            return Ok(());
        }
    };

    if info.adopted {
        // Ensure extracted Compose database containers are reachable on the panel proxy network
        // without restarting them, preserving their original Compose networks and DNS names.
        if let Err(error) = state
            .local_driver
            .attach_to_proxy_network(&active_container)
            .await
        {
            tracing::warn!(
                service_id = %info.service_id,
                container = %active_container,
                %error,
                "could not attach extracted database container to proxy network"
            );
        }
    }

    let repl_secret = ensure_replication_secret(state, info.service_id)
        .await
        .map_err(|e| anyhow::anyhow!(e.public_message()))?;
    if let Err(reason) =
        prepare_primary_for_replication(state, info, &active_container, &repl_secret).await
    {
        record_ha_node_error(
            &state.pool,
            info.service_id,
            self_id,
            "primary",
            &active_container,
            None,
            &reason,
        )
        .await;
        return Ok(());
    }

    let wal_lsn = probe_primary_position(state, info, &active_container).await;
    sqlx::query(
        "INSERT INTO database_ha_nodes \
           (service_id, server_id, role, container_id, container_name, bridge_container_name, state, replication_lag_bytes, replication_lag_seconds, wal_lsn, last_sync_at, last_error, updated_at) \
         VALUES ($1, $2, 'primary', $3, $4, NULL, 'primary', 0, 0.0, $5, now(), NULL, now()) \
         ON CONFLICT (service_id, server_id) DO UPDATE SET \
           role = 'primary', \
           container_id = EXCLUDED.container_id, \
           container_name = EXCLUDED.container_name, \
           bridge_container_name = NULL, \
           state = 'primary', \
           replication_lag_bytes = 0, \
           replication_lag_seconds = 0.0, \
           wal_lsn = COALESCE(EXCLUDED.wal_lsn, database_ha_nodes.wal_lsn), \
           last_sync_at = now(), \
           last_error = NULL, \
           updated_at = now()",
    )
    .bind(info.service_id)
    .bind(self_id)
    .bind(&info.current_container_id)
    .bind(&active_container)
    .bind(&wal_lsn)
    .execute(&state.pool)
    .await?;
    Ok(())
}

async fn prepare_primary_for_replication(
    state: &AppState,
    info: &DatabaseInfo,
    container: &str,
    repl_secret: &str,
) -> Result<(), String> {
    match info.engine {
        Engine::Postgres => {
            let pg_env = vec![("PGPASSWORD".into(), info.password.clone())];
            // 1. Verify wal_level != minimal and max_wal_senders >= 1 before touching anything.
            let check = exec_with_env(
                state,
                container,
                vec![
                    "psql".into(),
                    "-h".into(),
                    "127.0.0.1".into(),
                    "-p".into(),
                    info.port.to_string(),
                    "-U".into(),
                    info.username.clone(),
                    "-d".into(),
                    info.database.clone(),
                    "-t".into(),
                    "-A".into(),
                    "-F".into(),
                    "|".into(),
                    "-c".into(),
                    "SELECT current_setting('wal_level'), current_setting('max_wal_senders')::int"
                        .into(),
                ],
                pg_env.clone(),
                Duration::from_secs(10),
            )
            .await?;
            if check.exit_code != 0 {
                return Err(format!(
                    "PostgreSQL primary login check failed: {}",
                    check.output.trim()
                ));
            }
            if let Some(line) = check.output.lines().map(str::trim).find(|l| !l.is_empty()) {
                let parts: Vec<&str> = line.split('|').collect();
                if parts.len() >= 2 {
                    if parts[0] == "minimal" {
                        return Err(
                            "PostgreSQL wal_level is 'minimal'; set wal_level=replica to enable HA replication".into(),
                        );
                    }
                    if parts[1].parse::<i32>().unwrap_or(0) < 1 {
                        return Err(
                            "PostgreSQL max_wal_senders is 0; set max_wal_senders >= 2 to enable HA replication".into(),
                        );
                    }
                }
            }

            // 2. Ensure dedicated replication role exists.
            let escaped = repl_secret.replace('\'', "''");
            let sql = format!(
                "DO $$ BEGIN \
                 IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{HA_REPLICATION_USER}') THEN \
                   CREATE ROLE {HA_REPLICATION_USER} WITH REPLICATION LOGIN PASSWORD '{escaped}'; \
                 ELSE \
                   ALTER ROLE {HA_REPLICATION_USER} WITH REPLICATION LOGIN PASSWORD '{escaped}'; \
                 END IF; \
                 END $$;"
            );
            let role_out = exec_with_env(
                state,
                container,
                vec![
                    "psql".into(),
                    "-h".into(),
                    "127.0.0.1".into(),
                    "-p".into(),
                    info.port.to_string(),
                    "-U".into(),
                    info.username.clone(),
                    "-d".into(),
                    info.database.clone(),
                    "-c".into(),
                    sql,
                ],
                pg_env.clone(),
                Duration::from_secs(10),
            )
            .await?;
            if role_out.exit_code != 0 {
                return Err(format!(
                    "Could not create replication role '{HA_REPLICATION_USER}' (login may require SUPERUSER or CREATEROLE): {}",
                    role_out.output.trim()
                ));
            }

            // 3. Prepend replication rule to pg_hba.conf so earlier catch-all rules cannot shadow it,
            // preserving ownership/permissions, then reload config.
            let data_dir = info
                .data_directory
                .as_deref()
                .filter(|d| !d.is_empty())
                .unwrap_or("/var/lib/postgresql/data");
            let hba_script = format!(
                "set -e; HBA='{data_dir}/pg_hba.conf'; \
                 if ! grep -q '^host replication {HA_REPLICATION_USER} ' \"$HBA\"; then \
                   TMP=\"$HBA.rudder.tmp\"; \
                   {{ printf 'host replication {HA_REPLICATION_USER} all scram-sha-256\\n'; cat \"$HBA\"; }} > \"$TMP\"; \
                   cat \"$TMP\" > \"$HBA\"; \
                   rm -f \"$TMP\"; \
                 fi"
            );
            let hba_out = exec_with_env(
                state,
                container,
                vec!["sh".into(), "-c".into(), hba_script],
                Vec::new(),
                Duration::from_secs(5),
            )
            .await?;
            if hba_out.exit_code != 0 {
                return Err(format!(
                    "Could not update pg_hba.conf in '{data_dir}': {}",
                    hba_out.output.trim()
                ));
            }

            let reload = exec_with_env(
                state,
                container,
                vec![
                    "psql".into(),
                    "-h".into(),
                    "127.0.0.1".into(),
                    "-p".into(),
                    info.port.to_string(),
                    "-U".into(),
                    info.username.clone(),
                    "-d".into(),
                    info.database.clone(),
                    "-t".into(),
                    "-A".into(),
                    "-c".into(),
                    "SELECT pg_reload_conf();".into(),
                ],
                pg_env,
                Duration::from_secs(5),
            )
            .await?;
            if reload.exit_code != 0 {
                return Err(format!("pg_reload_conf() failed: {}", reload.output.trim()));
            }
            Ok(())
        }
        Engine::Mysql | Engine::Mariadb => {
            let root_pw = info
                .root_password
                .as_deref()
                .unwrap_or(info.password.as_str());
            let env = vec![("MYSQL_PWD".into(), root_pw.to_owned())];
            let bin = if info.engine == Engine::Mariadb {
                "mariadb"
            } else {
                "mysql"
            };
            let binlog_check = exec_with_env(
                state,
                container,
                vec![
                    bin.into(),
                    "--protocol=TCP".into(),
                    "--host=127.0.0.1".into(),
                    format!("--port={}", info.port),
                    "-uroot".into(),
                    "-N".into(),
                    "-B".into(),
                    "-e".into(),
                    "SELECT @@log_bin;".into(),
                ],
                env.clone(),
                Duration::from_secs(10),
            )
            .await?;
            if binlog_check.exit_code != 0 {
                return Err(format!(
                    "MySQL/MariaDB primary check failed: {}",
                    binlog_check.output.trim()
                ));
            }
            if binlog_check.output.trim() == "0" {
                return Err(
                    "Binary logging (log_bin) is disabled on this primary; enable --log-bin to use HA replication".into(),
                );
            }
            let escaped = repl_secret.replace('\'', "''");
            let sql = format!(
                "CREATE USER IF NOT EXISTS '{HA_REPLICATION_USER}'@'%' IDENTIFIED BY '{escaped}'; \
                 GRANT REPLICATION SLAVE ON *.* TO '{HA_REPLICATION_USER}'@'%'; \
                 FLUSH PRIVILEGES;"
            );
            let grant = exec_with_env(
                state,
                container,
                vec![
                    bin.into(),
                    "--protocol=TCP".into(),
                    "--host=127.0.0.1".into(),
                    format!("--port={}", info.port),
                    "-uroot".into(),
                    "-e".into(),
                    sql,
                ],
                env,
                Duration::from_secs(10),
            )
            .await?;
            if grant.exit_code != 0 {
                return Err(format!(
                    "Could not create MySQL/MariaDB replication user: {}",
                    grant.output.trim()
                ));
            }
            Ok(())
        }
        Engine::Redis | Engine::Mongo => Ok(()),
    }
}

async fn probe_primary_position(
    state: &AppState,
    info: &DatabaseInfo,
    container: &str,
) -> Option<String> {
    match info.engine {
        Engine::Postgres => {
            let out = exec_with_env(
                state,
                container,
                vec![
                    "psql".into(),
                    "-h".into(),
                    "127.0.0.1".into(),
                    "-p".into(),
                    info.port.to_string(),
                    "-t".into(),
                    "-A".into(),
                    "-U".into(),
                    info.username.clone(),
                    "-d".into(),
                    info.database.clone(),
                    "-c".into(),
                    "SELECT pg_current_wal_lsn()::text".into(),
                ],
                vec![("PGPASSWORD".into(), info.password.clone())],
                Duration::from_secs(5),
            )
            .await
            .ok()?;
            let trimmed = out.output.trim();
            (!trimmed.is_empty() && out.exit_code == 0).then(|| trimmed.to_owned())
        }
        Engine::Redis => {
            let env = if info.password.is_empty() {
                Vec::new()
            } else {
                vec![("REDISCLI_AUTH".into(), info.password.clone())]
            };
            let out = exec_with_env(
                state,
                container,
                vec![
                    "redis-cli".into(),
                    "-p".into(),
                    info.port.to_string(),
                    "INFO".into(),
                    "replication".into(),
                ],
                env,
                Duration::from_secs(5),
            )
            .await
            .ok()?;
            parse_redis_replication_info(&out.output).wal_lsn
        }
        Engine::Mysql | Engine::Mariadb | Engine::Mongo => None,
    }
}

async fn reconcile_standby_node(
    state: &AppState,
    info: &DatabaseInfo,
    self_id: Uuid,
) -> anyhow::Result<()> {
    let bridge_name = ha_bridge_container_name(&info.service_id.to_string());
    let replica_name = ha_replica_container_name(&info.container);
    let replica_vol = if info.volume.is_empty() {
        format!("db-{}-replica", info.container)
    } else {
        ha_replica_volume_name(&info.volume)
    };

    // 0. Split-brain protection: if this node used to host the primary container before a
    // promotion moved leadership elsewhere, stop the stale primary container (keeping its volume intact).
    if state
        .local_driver
        .container_running(&info.container)
        .await
        .unwrap_or(false)
    {
        tracing::warn!(
            service_id = %info.service_id,
            container = %info.container,
            "stopping demoted primary container on standby node to prevent split-brain"
        );
        let _ = state.local_driver.stop_container(&info.container, 15).await;
    }

    // 1. Ensure the authenticated WSS TCP bridge container is running on this peer primary node.
    ensure_service_db_bridge(state, info, &bridge_name).await?;

    // 2. Ensure the local parallel standby container is running and streaming.
    let running = state
        .local_driver
        .container_running(&replica_name)
        .await
        .unwrap_or(false);
    if !running {
        start_standby_container(
            state,
            info,
            self_id,
            &bridge_name,
            &replica_name,
            &replica_vol,
        )
        .await?;
    }

    // 3. Probe replication status & lag.
    let mut lag = probe_standby_lag(state, info, &replica_name).await;
    // For MySQL/MariaDB, retry linking once the newly booted standby accepts connections.
    if !lag.streaming && matches!(info.engine, Engine::Mysql | Engine::Mariadb) {
        if let Ok(repl_secret) = ensure_replication_secret(state, info.service_id).await {
            configure_mysql_standby_link(state, info, &replica_name, &bridge_name, &repl_secret)
                .await;
            lag = probe_standby_lag(state, info, &replica_name).await;
        }
    }
    let node_state = if lag.streaming {
        "streaming"
    } else {
        "initializing"
    };
    let cid = state
        .local_driver
        .container_snapshot(&replica_name)
        .await
        .ok()
        .flatten()
        .map(|s| s.id);

    sqlx::query(
        "INSERT INTO database_ha_nodes \
           (service_id, server_id, role, container_id, container_name, bridge_container_name, state, replication_lag_bytes, replication_lag_seconds, wal_lsn, last_sync_at, last_error, updated_at) \
         VALUES ($1, $2, 'standby', $3, $4, $5, $6, $7, $8, $9, now(), NULL, now()) \
         ON CONFLICT (service_id, server_id) DO UPDATE SET \
           role = 'standby', \
           container_id = COALESCE(EXCLUDED.container_id, database_ha_nodes.container_id), \
           container_name = EXCLUDED.container_name, \
           bridge_container_name = EXCLUDED.bridge_container_name, \
           state = EXCLUDED.state, \
           replication_lag_bytes = EXCLUDED.replication_lag_bytes, \
           replication_lag_seconds = EXCLUDED.replication_lag_seconds, \
           wal_lsn = COALESCE(EXCLUDED.wal_lsn, database_ha_nodes.wal_lsn), \
           last_sync_at = now(), \
           last_error = NULL, \
           updated_at = now()",
    )
    .bind(info.service_id)
    .bind(self_id)
    .bind(&cid)
    .bind(&replica_name)
    .bind(&bridge_name)
    .bind(node_state)
    .bind(lag.lag_bytes)
    .bind(lag.lag_seconds)
    .bind(&lag.wal_lsn)
    .execute(&state.pool)
    .await?;
    Ok(())
}

async fn ensure_service_db_bridge(
    state: &AppState,
    info: &DatabaseInfo,
    bridge_name: &str,
) -> anyhow::Result<()> {
    if state
        .local_driver
        .container_running(bridge_name)
        .await
        .unwrap_or(false)
    {
        return Ok(());
    }
    let panel_base = state
        .config
        .public_url
        .as_deref()
        .map(|u| u.trim_end_matches('/').to_owned())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "DYMINI_PANEL_PUBLIC_URL is required on peer primary nodes to open HA database bridges"
            )
        })?;
    let upstream = format!(
        "{panel_base}/mcp/api/v1/cluster/service-db-tunnel/{}",
        info.service_id
    );
    let panel_image = state
        .local_driver
        .container_snapshot(&state.config.self_container)
        .await
        .ok()
        .flatten()
        .map(|s| s.image)
        .filter(|img| !img.is_empty())
        .unwrap_or_else(|| format!("ghcr.io/dymini/panel:{}", dymini_panel_core::VERSION));

    let _ = state.local_driver.remove_container(bridge_name, true).await;
    let spec = ContainerSpec {
        name: bridge_name.to_owned(),
        image: panel_image,
        env: Vec::new(),
        command: vec![
            "db-bridge".into(),
            "--upstream".into(),
            upstream,
            "--token-file".into(),
            BRIDGE_TOKEN_CONTAINER_PATH.into(),
            "--listen".into(),
            format!("0.0.0.0:{}", info.port),
        ],
        ports: Vec::new(),
        volumes: vec![VolumeMount {
            source: BRIDGE_TOKEN_HOST_PATH.into(),
            target: BRIDGE_TOKEN_CONTAINER_PATH.into(),
            read_only: true,
        }],
        memory_bytes: Some(128 * 1024 * 1024),
        nano_cpus: None,
        restart: "unless-stopped".into(),
        network: Some(PROXY_NETWORK.into()),
        labels: vec![
            ("dymini-panel.managed".into(), "true".into()),
            ("dymini-panel.kind".into(), "database-ha-bridge".into()),
            ("dymini-panel.service".into(), info.service_id.to_string()),
        ],
    };
    let id = state.local_driver.create_container(&spec).await?;
    state.local_driver.start_container(&id).await?;
    Ok(())
}

async fn start_standby_container(
    state: &AppState,
    info: &DatabaseInfo,
    self_id: Uuid,
    bridge_host: &str,
    replica_name: &str,
    replica_volume: &str,
) -> anyhow::Result<()> {
    let image = if info.image.is_empty() {
        format!("{}:{}", info.engine.as_str(), info.version)
    } else {
        info.image.clone()
    };
    state.local_driver.pull_image(&image, None).await?;
    let _ = state
        .local_driver
        .remove_container(replica_name, true)
        .await;

    let repl_secret = ensure_replication_secret(state, info.service_id)
        .await
        .map_err(|e| anyhow::anyhow!(e.public_message()))?;

    let (env, command, volume_target) = match info.engine {
        Engine::Redis => {
            let mut cmd = vec!["redis-server".into()];
            if !info.password.is_empty() {
                cmd.extend([
                    "--requirepass".into(),
                    info.password.clone(),
                    "--masterauth".into(),
                    info.password.clone(),
                ]);
            }
            cmd.extend([
                "--replicaof".into(),
                bridge_host.to_owned(),
                info.port.to_string(),
                "--appendonly".into(),
                "yes".into(),
            ]);
            (Vec::new(), cmd, "/data".to_owned())
        }
        Engine::Postgres => {
            let app_name = format!("standby_{}", &self_id.simple().to_string()[..8]);
            // Only clone with `pg_basebackup -R` when the standby volume is empty.
            // `pg_basebackup -R` writes `standby.signal` and `primary_conninfo` into `postgresql.auto.conf`,
            // so if this standby is later promoted with `pg_promote()`, a container restart will NOT
            // force it back into standby mode!
            let bootstrap_script = format!(
                "set -e; \
                 if [ ! -s /var/lib/postgresql/data/PG_VERSION ]; then \
                   rm -rf /var/lib/postgresql/data/*; \
                   PGPASSWORD=\"$REPL_PASSWORD\" pg_basebackup -h {bridge_host} -p {port} -U {HA_REPLICATION_USER} -D /var/lib/postgresql/data -Fp -Xs -P -R; \
                   printf \"\\nprimary_conninfo = 'host={bridge_host} port={port} user={HA_REPLICATION_USER} password=%s application_name={app_name}'\\n\" \"$REPL_PASSWORD\" >> /var/lib/postgresql/data/postgresql.auto.conf; \
                   chown -R postgres:postgres /var/lib/postgresql/data; \
                   chmod 0700 /var/lib/postgresql/data; \
                 fi; \
                 exec docker-entrypoint.sh postgres -c hot_standby=on",
                port = info.port,
            );
            (
                vec![
                    ("POSTGRES_USER".into(), info.username.clone()),
                    ("POSTGRES_PASSWORD".into(), info.password.clone()),
                    ("POSTGRES_DB".into(), info.database.clone()),
                    ("REPL_PASSWORD".into(), repl_secret.clone()),
                ],
                vec!["sh".into(), "-c".into(), bootstrap_script],
                "/var/lib/postgresql/data".to_owned(),
            )
        }
        Engine::Mysql | Engine::Mariadb => {
            let server_id = mysql_replica_server_id(self_id.as_bytes());
            let root_pw = info
                .root_password
                .clone()
                .unwrap_or_else(|| info.password.clone());
            let env = if info.engine == Engine::Mariadb {
                vec![
                    ("MARIADB_USER".into(), info.username.clone()),
                    ("MARIADB_PASSWORD".into(), info.password.clone()),
                    ("MARIADB_DATABASE".into(), info.database.clone()),
                    ("MARIADB_ROOT_PASSWORD".into(), root_pw),
                ]
            } else {
                vec![
                    ("MYSQL_USER".into(), info.username.clone()),
                    ("MYSQL_PASSWORD".into(), info.password.clone()),
                    ("MYSQL_DATABASE".into(), info.database.clone()),
                    ("MYSQL_ROOT_PASSWORD".into(), root_pw),
                ]
            };
            (
                env,
                vec![
                    format!("--server-id={server_id}"),
                    "--read-only=ON".into(),
                    "--relay-log=relay-bin".into(),
                ],
                "/var/lib/mysql".to_owned(),
            )
        }
        Engine::Mongo => {
            anyhow::bail!("MongoDB does not support automatic parallel standby conversion");
        }
    };

    let spec = ContainerSpec {
        name: replica_name.to_owned(),
        image,
        env,
        command,
        ports: Vec::new(),
        volumes: vec![VolumeMount {
            source: replica_volume.to_owned(),
            target: volume_target,
            read_only: false,
        }],
        memory_bytes: info.memory_bytes,
        nano_cpus: info.nano_cpus,
        restart: "unless-stopped".into(),
        network: Some(PROXY_NETWORK.into()),
        labels: vec![
            ("dymini-panel.managed".into(), "true".into()),
            ("dymini-panel.service".into(), info.service_id.to_string()),
            ("dymini-panel.kind".into(), "database-ha-standby".into()),
            ("dymini-panel.engine".into(), info.engine.as_str().into()),
        ],
    };
    let id = state.local_driver.create_container(&spec).await?;
    state.local_driver.start_container(&id).await?;

    // For MySQL/MariaDB, configure replication source once the container accepts connections.
    if matches!(info.engine, Engine::Mysql | Engine::Mariadb) {
        configure_mysql_standby_link(state, info, replica_name, bridge_host, &repl_secret).await;
    }
    Ok(())
}

async fn configure_mysql_standby_link(
    state: &AppState,
    info: &DatabaseInfo,
    replica_name: &str,
    bridge_host: &str,
    repl_secret: &str,
) {
    let root_pw = info
        .root_password
        .as_deref()
        .unwrap_or(info.password.as_str());
    let escaped = repl_secret.replace('\'', "''");
    let (bin, sql) = if info.engine == Engine::Mariadb {
        (
            "mariadb",
            format!(
                "STOP SLAVE; \
                 CHANGE MASTER TO MASTER_HOST='{bridge_host}', MASTER_PORT={port}, MASTER_USER='{HA_REPLICATION_USER}', MASTER_PASSWORD='{escaped}'; \
                 START SLAVE;",
                port = info.port
            ),
        )
    } else {
        (
            "mysql",
            format!(
                "STOP REPLICA; \
                 CHANGE REPLICATION SOURCE TO SOURCE_HOST='{bridge_host}', SOURCE_PORT={port}, SOURCE_USER='{HA_REPLICATION_USER}', SOURCE_PASSWORD='{escaped}', GET_SOURCE_PUBLIC_KEY=1; \
                 START REPLICA;",
                port = info.port
            ),
        )
    };
    let _ = exec_with_env(
        state,
        replica_name,
        vec![bin.into(), "-uroot".into(), "-e".into(), sql],
        vec![("MYSQL_PWD".into(), root_pw.to_owned())],
        Duration::from_secs(10),
    )
    .await;
}

async fn probe_standby_lag(
    state: &AppState,
    info: &DatabaseInfo,
    replica_name: &str,
) -> DatabaseHaLag {
    match info.engine {
        Engine::Postgres => {
            let query = "SELECT pg_is_in_recovery(), \
                COALESCE(pg_last_wal_replay_lsn()::text, ''), \
                COALESCE(pg_wal_lsn_diff(pg_last_wal_receive_lsn(), pg_last_wal_replay_lsn())::bigint, 0), \
                COALESCE(EXTRACT(EPOCH FROM (now() - pg_last_xact_replay_timestamp())), 0)";
            let Ok(out) = exec_with_env(
                state,
                replica_name,
                vec![
                    "psql".into(),
                    "-h".into(),
                    "127.0.0.1".into(),
                    "-p".into(),
                    "5432".into(),
                    "-t".into(),
                    "-A".into(),
                    "-F".into(),
                    "|".into(),
                    "-U".into(),
                    info.username.clone(),
                    "-d".into(),
                    info.database.clone(),
                    "-c".into(),
                    query.into(),
                ],
                vec![("PGPASSWORD".into(), info.password.clone())],
                Duration::from_secs(5),
            )
            .await
            else {
                return DatabaseHaLag::default();
            };
            if out.exit_code != 0 {
                return DatabaseHaLag::default();
            }
            parse_postgres_standby_status(&out.output)
        }
        Engine::Redis => {
            let env = if info.password.is_empty() {
                Vec::new()
            } else {
                vec![("REDISCLI_AUTH".into(), info.password.clone())]
            };
            let Ok(out) = exec_with_env(
                state,
                replica_name,
                vec!["redis-cli".into(), "INFO".into(), "replication".into()],
                env,
                Duration::from_secs(5),
            )
            .await
            else {
                return DatabaseHaLag::default();
            };
            if out.exit_code != 0 {
                return DatabaseHaLag::default();
            }
            parse_redis_replication_info(&out.output)
        }
        Engine::Mysql | Engine::Mariadb => {
            let root_pw = info
                .root_password
                .as_deref()
                .unwrap_or(info.password.as_str());
            let (bin, sql) = if info.engine == Engine::Mariadb {
                ("mariadb", "SHOW SLAVE STATUS\\G")
            } else {
                ("mysql", "SHOW REPLICA STATUS\\G")
            };
            let Ok(out) = exec_with_env(
                state,
                replica_name,
                vec![bin.into(), "-uroot".into(), "-e".into(), sql.into()],
                vec![("MYSQL_PWD".into(), root_pw.to_owned())],
                Duration::from_secs(5),
            )
            .await
            else {
                return DatabaseHaLag::default();
            };
            if out.exit_code != 0 {
                return DatabaseHaLag::default();
            }
            parse_mysql_replica_status(&out.output)
        }
        Engine::Mongo => DatabaseHaLag::default(),
    }
}

/// Promote a local standby container on this primary node into a read-write primary.
async fn promote_local_standby(
    state: &AppState,
    info: &DatabaseInfo,
    self_id: Uuid,
) -> anyhow::Result<()> {
    let replica_name = ha_replica_container_name(&info.container);
    let bridge_name = ha_bridge_container_name(&info.service_id.to_string());

    if !state
        .local_driver
        .container_running(&replica_name)
        .await
        .unwrap_or(false)
    {
        record_ha_node_error(
            &state.pool,
            info.service_id,
            self_id,
            "primary",
            &replica_name,
            Some(&bridge_name),
            "standby container is not running on target node; cannot promote",
        )
        .await;
        anyhow::bail!("standby container {replica_name} is not running");
    }

    let promo_result = match info.engine {
        Engine::Postgres => {
            exec_with_env(
                state,
                &replica_name,
                vec![
                    "psql".into(),
                    "-h".into(),
                    "127.0.0.1".into(),
                    "-p".into(),
                    "5432".into(),
                    "-U".into(),
                    info.username.clone(),
                    "-d".into(),
                    info.database.clone(),
                    "-c".into(),
                    "SELECT pg_promote();".into(),
                ],
                vec![("PGPASSWORD".into(), info.password.clone())],
                Duration::from_secs(15),
            )
            .await
        }
        Engine::Redis => {
            let env = if info.password.is_empty() {
                Vec::new()
            } else {
                vec![("REDISCLI_AUTH".into(), info.password.clone())]
            };
            exec_with_env(
                state,
                &replica_name,
                vec![
                    "redis-cli".into(),
                    "REPLICAOF".into(),
                    "NO".into(),
                    "ONE".into(),
                ],
                env,
                Duration::from_secs(10),
            )
            .await
        }
        Engine::Mysql | Engine::Mariadb => {
            let root_pw = info
                .root_password
                .as_deref()
                .unwrap_or(info.password.as_str());
            let (bin, sql) = if info.engine == Engine::Mariadb {
                (
                    "mariadb",
                    "STOP SLAVE; RESET SLAVE ALL; SET GLOBAL read_only = OFF;",
                )
            } else {
                (
                    "mysql",
                    "STOP REPLICA; RESET REPLICA ALL; SET GLOBAL read_only = OFF;",
                )
            };
            exec_with_env(
                state,
                &replica_name,
                vec![bin.into(), "-uroot".into(), "-e".into(), sql.into()],
                vec![("MYSQL_PWD".into(), root_pw.to_owned())],
                Duration::from_secs(15),
            )
            .await
        }
        Engine::Mongo => Err("MongoDB promotion is not supported".into()),
    };

    match promo_result {
        Ok(out) if out.exit_code == 0 => {}
        Ok(out) => {
            let msg = format!("standby promotion failed: {}", out.output.trim());
            record_ha_node_error(
                &state.pool,
                info.service_id,
                self_id,
                "primary",
                &replica_name,
                Some(&bridge_name),
                &msg,
            )
            .await;
            anyhow::bail!("{msg}");
        }
        Err(err) => {
            let msg = format!("standby promotion failed: {err}");
            record_ha_node_error(
                &state.pool,
                info.service_id,
                self_id,
                "primary",
                &replica_name,
                Some(&bridge_name),
                &msg,
            )
            .await;
            anyhow::bail!("{msg}");
        }
    }

    let _ = state
        .local_driver
        .remove_container(&bridge_name, true)
        .await;
    sqlx::query(
        "UPDATE database_ha_nodes \
         SET role = 'primary', state = 'primary', bridge_container_name = NULL, \
             replication_lag_bytes = 0, replication_lag_seconds = 0.0, \
             last_sync_at = now(), last_error = NULL, updated_at = now() \
         WHERE service_id = $1 AND server_id = $2",
    )
    .bind(info.service_id)
    .bind(self_id)
    .execute(&state.pool)
    .await?;
    Ok(())
}

async fn cleanup_disabled_standbys(state: &AppState, self_id: Uuid) {
    let stale: Vec<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT n.service_id, n.container_name, n.bridge_container_name \
         FROM database_ha_nodes n \
         JOIN services s ON s.id = n.service_id \
         WHERE n.server_id = $1 AND n.role = 'standby' AND NOT s.ha_enabled",
    )
    .bind(self_id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();

    for (service_id, cname, bname) in stale {
        if let Some(name) = cname.filter(|v| !v.is_empty()) {
            let _ = state.local_driver.remove_container(&name, true).await;
        }
        if let Some(name) = bname.filter(|v| !v.is_empty()) {
            let _ = state.local_driver.remove_container(&name, true).await;
        }
        let _ =
            sqlx::query("DELETE FROM database_ha_nodes WHERE service_id = $1 AND server_id = $2")
                .bind(service_id)
                .bind(self_id)
                .execute(&state.pool)
                .await;
    }
}

async fn record_ha_node_error(
    pool: &sqlx::PgPool,
    service_id: Uuid,
    server_id: Uuid,
    role: &str,
    container_name: &str,
    bridge_container_name: Option<&str>,
    message: &str,
) {
    let trimmed: String = message.chars().take(500).collect();
    let _ = sqlx::query(
        "INSERT INTO database_ha_nodes \
           (service_id, server_id, role, container_name, bridge_container_name, state, last_error, updated_at) \
         VALUES ($1, $2, $3, $4, $5, 'error', $6, now()) \
         ON CONFLICT (service_id, server_id) DO UPDATE SET \
           state = 'error', \
           last_error = EXCLUDED.last_error, \
           updated_at = now()",
    )
    .bind(service_id)
    .bind(server_id)
    .bind(role)
    .bind(container_name)
    .bind(bridge_container_name)
    .bind(trimmed)
    .execute(pool)
    .await;
}
