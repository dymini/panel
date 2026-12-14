//! Dual-primary / multi-primary cluster coordination:
//! - PostgreSQL session advisory lock leader election for singleton schedules.
//! - Primary node heartbeats and local `cloudflared` replica inventory reporting.
//! - Declarative reconciler syncing shared Cloudflare Tunnel connectors,
//!   TunnelProxy / Traefik / Edge routes, and active-active replicated services.
//! - Built-in `db-bridge` TCP-over-WebSocket client so a second primary node can
//!   share PostgreSQL even when the first primary sits behind a Cloudflare Tunnel
//!   with all inbound ports closed.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context};
use bytes::Bytes;
use chrono::Utc;
use dymini_panel_core::{replica_container_name, NodeDriver, MAX_TUNNEL_REPLICAS};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use uuid::Uuid;

use crate::cloudflare as cf;
use crate::state::AppState;
use crate::tunnel::TunnelReplica;

/// PostgreSQL session-level advisory lock key for cluster singleton leadership.
const CLUSTER_LEADER_LOCK_KEY: i64 = 782_644_999;

const LEADER_POLL_INTERVAL: Duration = Duration::from_secs(5);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const DB_BRIDGE_MAX_RETRIES: usize = 12;

/// Hold or compete for the cluster leader advisory lock on a dedicated pooled
/// PostgreSQL connection. Only the leader runs cluster-singleton schedules such
/// as scheduled backups, alert notifications, rollups, and log retention.
pub async fn run_leader_election(state: AppState) {
    // Until proven otherwise in a multi-primary cluster, start as false and
    // acquire leadership immediately on the first iteration.
    state.cluster_leader.store(false, Ordering::Relaxed);
    let mut held: Option<sqlx::pool::PoolConnection<sqlx::Postgres>> = None;
    loop {
        if let Some(conn) = held.as_mut() {
            let alive = sqlx::query_scalar::<_, i32>("SELECT 1")
                .fetch_one(&mut **conn)
                .await
                .is_ok();
            if !alive {
                tracing::warn!("cluster leader database session dropped; releasing leadership");
                if let Some(mut bad) = held.take() {
                    bad.close_on_drop();
                }
                state.cluster_leader.store(false, Ordering::Relaxed);
            }
        }
        if held.is_none() {
            match state.pool.acquire().await {
                Ok(mut conn) => {
                    match sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
                        .bind(CLUSTER_LEADER_LOCK_KEY)
                        .fetch_one(&mut *conn)
                        .await
                    {
                        Ok(true) => {
                            tracing::info!("acquired primary cluster leadership");
                            state.cluster_leader.store(true, Ordering::Relaxed);
                            held = Some(conn);
                            if let Ok(Some(self_id)) = state.self_server_id().await {
                                let _ = sqlx::query(
                                    "UPDATE servers \
                                     SET is_cluster_leader = (id = $1) \
                                     WHERE kind IN ('local', 'primary')",
                                )
                                .bind(self_id)
                                .execute(&state.pool)
                                .await;
                            }
                        }
                        Ok(false) => {
                            state.cluster_leader.store(false, Ordering::Relaxed);
                        }
                        Err(error) => {
                            tracing::debug!(%error, "cluster leader lock check failed");
                            conn.close_on_drop();
                            state.cluster_leader.store(false, Ordering::Relaxed);
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "cluster leader pool acquire failed");
                    state.cluster_leader.store(false, Ordering::Relaxed);
                }
            }
        }
        tokio::time::sleep(LEADER_POLL_INTERVAL).await;
    }
}

/// Background heartbeat and declarative reconciler run on every primary node.
pub async fn run_reconciler(state: AppState) {
    let mut last_heartbeat = tokio::time::Instant::now() - HEARTBEAT_INTERVAL;
    let mut last_tunnel_sig: Option<(Option<String>, bool, i32, Option<String>)> = None;
    loop {
        if last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL {
            if let Err(error) = heartbeat_once(&state).await {
                tracing::debug!(%error, "primary node heartbeat failed");
            }
            last_heartbeat = tokio::time::Instant::now();
        }
        if let Err(error) = reconcile_once(&state, &mut last_tunnel_sig).await {
            tracing::debug!(%error, "primary cluster reconciliation failed");
        }
        tokio::time::sleep(RECONCILE_INTERVAL).await;
    }
}

/// Collect local `cloudflared` replica containers running on this primary node.
pub(crate) async fn local_tunnel_replicas(state: &AppState) -> Result<Vec<TunnelReplica>, String> {
    let containers = tokio::time::timeout(
        Duration::from_secs(8),
        state.local_driver.tunnel_containers(),
    )
    .await
    .map_err(|_| "Docker did not answer within eight seconds".to_owned())?
    .map_err(|e| e.to_string())?;
    let mut replicas = Vec::with_capacity(containers.len());
    for container in containers {
        let output = if container.running {
            tokio::time::timeout(
                Duration::from_secs(3),
                state.local_driver.exec(
                    &container.id,
                    vec!["cloudflared".into(), "--version".into()],
                ),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|r| r.exit_code == 0)
        } else {
            None
        };
        let uptime = container
            .started_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| (Utc::now().timestamp() - at.timestamp()).max(0));
        replicas.push(TunnelReplica {
            id: container.id,
            name: container.name,
            image: container.image,
            digest: container.digest,
            version: output.and_then(|r| crate::tunnel::running_version(&r.output)),
            state: container.state,
            uptime_seconds: container.running.then_some(uptime).flatten(),
            restarts: container.restarts,
        });
    }
    Ok(replicas)
}

pub(crate) async fn heartbeat_once(state: &AppState) -> anyhow::Result<()> {
    let Some(self_id) = state.self_server_id().await? else {
        return Ok(());
    };
    let replicas = local_tunnel_replicas(state).await.unwrap_or_default();
    let running = replicas.iter().filter(|r| r.state == "running").count() as i32;
    let status_json = serde_json::to_value(&replicas).unwrap_or_else(|_| serde_json::json!([]));
    let is_leader = state.is_cluster_leader();
    sqlx::query(
        "UPDATE servers \
         SET status = 'online', \
             last_heartbeat_at = now(), \
             cluster_version = $2, \
             tunnel_replicas_running = $3, \
             tunnel_status = $4, \
             is_cluster_leader = $5, \
             peer_url = COALESCE($6, peer_url), \
             updated_at = now() \
         WHERE id = $1",
    )
    .bind(self_id)
    .bind(dymini_panel_core::VERSION)
    .bind(running)
    .bind(status_json)
    .bind(is_leader)
    .bind(&state.config.peer_url)
    .execute(&state.pool)
    .await?;

    // Mark silent peer primaries offline when heartbeats stop arriving.
    if is_leader {
        sqlx::query(
            "UPDATE servers \
             SET status = 'offline', is_cluster_leader = FALSE, tunnel_replicas_running = 0 \
             WHERE kind IN ('local', 'primary') \
               AND id <> $1 \
               AND status = 'online' \
               AND last_heartbeat_at IS NOT NULL \
               AND last_heartbeat_at < now() - INTERVAL '45 seconds'",
        )
        .bind(self_id)
        .execute(&state.pool)
        .await?;
    }
    Ok(())
}

async fn reconcile_once(
    state: &AppState,
    last_tunnel_sig: &mut Option<(Option<String>, bool, i32, Option<String>)>,
) -> anyhow::Result<()> {
    let Some(self_id) = state.self_server_id().await? else {
        return Ok(());
    };

    // 1. Keep process-wide Cloudflare Access / tunnel mode fresh across primaries.
    cf::refresh_mode(state).await;

    // 2. Reconcile local cloudflared connectors with shared tunnel token.
    let settings = cf::load(&state.pool)
        .await
        .map_err(|e| anyhow::anyhow!(e.public_message()))?;
    let (tunnel_enabled, tunnel_replicas): (bool, i32) =
        sqlx::query_as("SELECT tunnel_enabled, tunnel_replicas FROM servers WHERE id = $1")
            .bind(self_id)
            .fetch_one(&state.pool)
            .await?;
    let pinned_version: Option<String> =
        sqlx::query_scalar("SELECT cloudflared_version FROM cloudflare_settings WHERE id = TRUE")
            .fetch_one(&state.pool)
            .await?;
    let desired_sig = (
        settings.tunnel_id.clone(),
        tunnel_enabled,
        tunnel_replicas,
        pinned_version.clone(),
    );

    let running_count = cf::replicas_running(state).await;
    let wanted = if settings.tunnel_id.is_some() && tunnel_enabled {
        tunnel_replicas.clamp(0, i32::from(MAX_TUNNEL_REPLICAS)) as u8
    } else {
        0
    };
    let needs_tunnel_reconcile = last_tunnel_sig.as_ref() != Some(&desired_sig)
        || (wanted > 0 && running_count != usize::from(wanted))
        || (wanted == 0 && running_count > 0);
    if needs_tunnel_reconcile {
        // Only mutate containers when no explicit tunnel mutation lock is held locally.
        if let Ok(_local_guard) = state.cloudflare.tunnel_lock.clone().try_lock_owned() {
            if wanted == 0 {
                if running_count > 0 {
                    cf::remove_replicas(state).await;
                }
                *last_tunnel_sig = Some(desired_sig);
            } else if let Ok(token) = cf::tunnel_token(state, &settings) {
                let mut version_drift = false;
                if let Some(target_ver) = pinned_version.as_deref() {
                    if !state.config.cloudflared_image_overridden {
                        if let Ok(local) = local_tunnel_replicas(state).await {
                            version_drift = local.iter().any(|r| {
                                r.state == "running"
                                    && r.version.as_deref().is_some_and(|v| v != target_ver)
                            });
                        }
                    }
                }
                match cf::scale_replicas(state, &token, wanted, version_drift).await {
                    Ok(()) => {
                        *last_tunnel_sig = Some(desired_sig);
                    }
                    Err(error) => {
                        tracing::warn!(
                            message = %error.public_message(),
                            wanted,
                            "could not reconcile local Cloudflare tunnel connectors"
                        );
                    }
                }
            }
        }
    }

    // 3. Reconcile local routes, TunnelProxy, certificates, and cache rules when version advances.
    let db_route_version: i64 =
        sqlx::query_scalar("SELECT cluster_route_version FROM panel_settings WHERE id = TRUE")
            .fetch_one(&state.pool)
            .await?;
    let current_route_version = state.cluster_route_version.load(Ordering::Relaxed);
    if db_route_version > current_route_version {
        if let Err(error) = crate::publish::publish_local_routes(state).await {
            tracing::warn!(
                message = %error.public_message(),
                db_route_version,
                "could not reconcile local routes for primary node"
            );
        } else {
            state
                .cluster_route_version
                .store(db_route_version, Ordering::Relaxed);
            let _ = sqlx::query("UPDATE servers SET last_cluster_sync_at = now() WHERE id = $1")
                .bind(self_id)
                .execute(&state.pool)
                .await;
        }
    }

    // 4. Reconcile active-active replicated application services onto this primary node.
    let replicated_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT s.id FROM services s \
         JOIN servers sv ON sv.id = s.server_id \
         WHERE s.kind = 'application' \
           AND s.cluster_replicated = TRUE \
           AND s.status = 'running' \
           AND s.current_image IS NOT NULL \
           AND sv.kind IN ('local', 'primary')",
    )
    .fetch_all(&state.pool)
    .await?;
    for service_id in replicated_ids {
        if let Err(error) =
            crate::deploy::reconcile_replicated_service(state, self_id, service_id).await
        {
            tracing::warn!(
                %service_id,
                message = %error.public_message(),
                "could not reconcile replicated service on primary node"
            );
        }
    }
    let _ = crate::deploy::cleanup_unreplicated_node_containers(state, self_id).await;

    // 5. Reconcile automatic parallel HA databases across primary nodes.
    if let Err(error) = crate::database_ha::reconcile_ha_databases(state, self_id).await {
        tracing::warn!(%error, "could not reconcile HA databases on primary node");
    }
    Ok(())
}

/// Extract the PostgreSQL `host:port` target from `DATABASE_URL` for `/api/v1/cluster/db-tunnel`.
pub fn parse_postgres_host_port(database_url: &str) -> anyhow::Result<(String, u16)> {
    let parsed = url::Url::parse(database_url).context("parse DATABASE_URL")?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .context("DATABASE_URL has no host")?;
    let port = parsed.port().unwrap_or(5432);
    Ok((host.to_owned(), port))
}

/// Build the WebSocket URL (`ws://` or `wss://`) for the database tunnel endpoint.
pub fn db_tunnel_ws_url(upstream: &str) -> anyhow::Result<String> {
    let mut url = url::Url::parse(upstream.trim()).context("invalid --upstream URL")?;
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => bail!("unsupported scheme '{other}' for db-bridge upstream"),
    };
    url.set_scheme(scheme)
        .map_err(|()| anyhow::anyhow!("cannot switch upstream URL to {scheme}"))?;
    if url.path() == "/" || url.path().is_empty() {
        url.set_path("/mcp/api/v1/cluster/db-tunnel");
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.into())
}

/// Run the local PostgreSQL TCP-over-WebSocket bridge on a secondary primary node.
/// Each incoming PostgreSQL connection is tunnelled over an authenticated WebSocket
/// to the database-hosting primary node, retrying automatically if a shared tunnel
/// load-balancer temporarily routes a handshake to a non-DB-hosting primary.
pub async fn run_db_bridge(upstream: &str, token: &str, listen: SocketAddr) -> anyhow::Result<()> {
    crate::agent::install_crypto_provider();
    let ws_url = db_tunnel_ws_url(upstream)?;
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("bind db-bridge on {listen}"))?;
    tracing::info!(%listen, upstream = %ws_url, "dymini-panel db-bridge listening");
    let token = token.trim().to_owned();
    if token.is_empty() {
        bail!("db-bridge token must not be empty");
    }
    loop {
        let (tcp, peer) = listener.accept().await.context("accept tcp connection")?;
        let ws_url = ws_url.clone();
        let token = token.clone();
        tokio::spawn(async move {
            if let Err(error) = bridge_connection(tcp, &ws_url, &token).await {
                tracing::debug!(%peer, %error, "db-bridge connection ended");
            }
        });
    }
}

async fn connect_ws_with_retry(
    ws_url: &str,
    token: &str,
) -> anyhow::Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>>
{
    let mut last_err = None;
    for attempt in 0..DB_BRIDGE_MAX_RETRIES {
        let mut req = ws_url.into_client_request().context("build ws request")?;
        let auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .context("invalid characters in bridge token")?;
        req.headers_mut().insert("Authorization", auth);
        match tokio_tungstenite::connect_async(req).await {
            Ok((socket, _)) => return Ok(socket),
            Err(WsError::Http(resp)) if resp.status().as_u16() == 503 => {
                // Hit a peer primary that does not directly host PostgreSQL;
                // retry promptly so Cloudflare Tunnel routes to the DB host.
                last_err = Some(anyhow::anyhow!(
                    "peer returned 503 (not DB host) on attempt {}",
                    attempt + 1
                ));
                tokio::time::sleep(Duration::from_millis(50 + (attempt as u64) * 25)).await;
            }
            Err(error) => {
                last_err = Some(anyhow::anyhow!(error));
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to connect to {ws_url}")))
}

async fn bridge_connection(tcp: TcpStream, ws_url: &str, token: &str) -> anyhow::Result<()> {
    let _ = tcp.set_nodelay(true);
    let ws = connect_ws_with_retry(ws_url, token).await?;
    let (mut ws_sink, mut ws_stream) = ws.split();
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let mut buf = [0u8; 16 * 1024];
    loop {
        tokio::select! {
            msg = ws_stream.next() => match msg {
                Some(Ok(Message::Binary(bytes))) => {
                    if tcp_write.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    let _ = ws_sink.send(Message::Pong(payload)).await;
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            read = tcp_read.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if ws_sink
                        .send(Message::Binary(Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    }
    let _ = ws_sink.close().await;
    Ok(())
}

/// Remove any orphaned replica names above `wanted` on this node.
#[allow(dead_code)]
pub(crate) fn replica_names(wanted: u8) -> Vec<String> {
    (1..=wanted).map(replica_container_name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_postgres_host_and_port() {
        assert_eq!(
            parse_postgres_host_port("postgres://u:p@dymini-panel-postgres:5432/db").unwrap(),
            ("dymini-panel-postgres".into(), 5432)
        );
        assert_eq!(
            parse_postgres_host_port("postgresql://u:p@10.0.0.5/db").unwrap(),
            ("10.0.0.5".into(), 5432)
        );
        assert_eq!(
            parse_postgres_host_port("postgres://u:p@db.internal:6432/db").unwrap(),
            ("db.internal".into(), 6432)
        );
        assert!(parse_postgres_host_port("not-a-url").is_err());
    }

    #[test]
    fn converts_upstream_url_to_db_tunnel_websocket_url() {
        assert_eq!(
            db_tunnel_ws_url("https://panel.example.com").unwrap(),
            "wss://panel.example.com/mcp/api/v1/cluster/db-tunnel"
        );
        assert_eq!(
            db_tunnel_ws_url("http://10.0.0.1:3000/").unwrap(),
            "ws://10.0.0.1:3000/mcp/api/v1/cluster/db-tunnel"
        );
        assert_eq!(
            db_tunnel_ws_url("wss://panel.example.com/mcp/api/v1/cluster/db-tunnel").unwrap(),
            "wss://panel.example.com/mcp/api/v1/cluster/db-tunnel"
        );
        assert!(db_tunnel_ws_url("ftp://example.com").is_err());
    }
}
