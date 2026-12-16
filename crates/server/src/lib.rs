//! Dymini Panel control plane library.
//!
//! The binary in `main.rs` loads configuration, initializes tracing, and calls
//! [`run`]. Tests construct an [`AppState`] and the [`router`] directly.

mod agent;
mod audit;
mod auth;
mod backup;
mod build_queue;
mod cache;
mod cloudflare;
mod cloudflare_zones;
mod cluster;
mod config;
pub mod database_ha;
mod db;
mod deploy;
mod docs;
mod domain_routing;
mod driver;
mod embed;
mod error;
mod events;
mod gate;
mod gitkey;
mod guard;
mod logs;
mod mailer;
mod mcp;
mod monitor;
mod nodes;
mod openapi;
mod panel;
mod plugins;
mod previews;
mod publish;
mod routes;
mod s3;
mod security;
mod shed;
mod stacks;
mod state;
mod static_pages;
pub mod telemetry;
mod templates;
mod tunnel;
mod tunnel_proxy;
mod tunnel_update;
mod update;

use anyhow::Context;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;

pub use agent::serve as serve_agents;
pub use build_queue::build_once;
pub use cluster::run_db_bridge;
pub use config::{Config, ConfigError, LogFormat, TrustedProxies};
pub use db::ensure_partitions;
pub use error::ApiError;
pub use logs::retention::run_once as apply_log_retention;
pub use monitor::notify::{deliver_once as deliver_notifications, sign as sign_webhook};
pub use monitor::rollup::{
    retention_once as apply_metrics_retention, rollup_once as rollup_metrics,
};
pub use monitor::{evaluate_alerts, insert_samples, Sample};
pub use nodes::driver_for as node_driver;
pub use panel::{Manifest as PanelManifest, RestoreOptions, RestoreReport};
pub use state::AppState;
pub use update::primary::{bootstrap_primary, receive as process_primary_update, receive_primary};
pub use update::{
    apply_panel, check as check_for_update, run_updater, target_edge_image, update_components,
    UpdaterArgs,
};

/// Bind the HTTP server, run migrations, and serve until shutdown.
pub async fn run(config: Config) -> anyhow::Result<()> {
    agent::install_crypto_provider();
    let pool = db::connect(&config).await?;
    db::MIGRATOR
        .run(&pool)
        .await
        .context("apply database migrations")?;
    db::ensure_partitions(&pool)
        .await
        .context("ensure daily partitions")?;
    let self_server_id = db::ensure_self_server(&pool, config.node_id)
        .await
        .context("ensure primary server identity")?;
    db::recover_interrupted(&pool, Some(self_server_id))
        .await
        .context("recover interrupted work")?;
    routes::account::prepare_setup_token(&pool, &config).await?;
    let settings = db::load_panel_settings(&pool).await?;
    tracing::info!(
        github_repo = %settings.github_repo,
        update_channel = %settings.update_channel,
        auto_update = settings.auto_update,
        %self_server_id,
        "panel settings loaded"
    );

    let addr = config.bind;
    let state = AppState::new(pool, config);
    state.set_self_server_id(self_server_id);
    tokio::spawn(cluster::run_leader_election(state.clone()));
    tokio::spawn(cluster::run_reconciler(state.clone()));
    cloudflare::refresh_mode(&state).await;
    logs::layer::install(state.logs.sender());
    start_log_pipeline(&state);
    let mut static_addr = addr;
    static_addr.set_port(state.config.static_origin_port);
    let static_listener = TcpListener::bind(static_addr)
        .await
        .with_context(|| format!("bind static page origin {static_addr}"))?;
    let static_app = static_page_router(state.clone());
    tokio::spawn(async move {
        if let Err(error) = axum::serve(static_listener, static_app)
            .with_graceful_shutdown(shutdown_signal())
            .await
        {
            tracing::error!(%error, "static page origin stopped");
        }
    });
    let mut tunnel_addr = addr;
    tunnel_addr.set_port(dymini_panel_core::TUNNEL_ORIGIN_PORT);
    let tunnel_listener = TcpListener::bind(tunnel_addr)
        .await
        .with_context(|| format!("bind Cloudflare Tunnel origin {tunnel_addr}"))?;
    if let Err(error) = publish::restore_tunnel_routes(&state).await {
        tracing::warn!(message = %error.public_message(), "could not restore local tunnel routes");
    }
    let tunnel_app = tunnel_proxy::router(state.clone());
    tokio::spawn(async move {
        if let Err(error) = axum::serve(
            tunnel_listener,
            tunnel_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await
        {
            tracing::error!(%error, "Cloudflare Tunnel origin stopped");
        }
    });
    let retention_state = state.clone();
    tokio::spawn(async move {
        loop {
            if retention_state.is_cluster_leader() {
                match logs::retention::run_once(&retention_state.pool).await {
                    Ok(report)
                        if report.deleted_rows > 0 || !report.dropped_partitions.is_empty() =>
                    {
                        tracing::info!(
                            deleted = report.deleted_rows,
                            dropped = ?report.dropped_partitions,
                            "log retention applied"
                        )
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!(%error, "log retention failed"),
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    });
    start_monitoring(&state);
    tokio::spawn(guard::run(state.clone()));
    let cache_state = state.clone();
    tokio::spawn(async move {
        loop {
            if let Err(error) = routes::cache::sample_cache(&cache_state).await {
                tracing::warn!(message = %error.public_message(), "cache sample failed");
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
    let edge_state = state.clone();
    tokio::spawn(async move {
        loop {
            if let Err(error) = edge_state.edge.flush(&edge_state).await {
                tracing::warn!(message = %error.public_message(), "edge counter flush failed");
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
    let maintain_state = state.clone();
    tokio::spawn(async move {
        loop {
            if maintain_state.is_cluster_leader() {
                if let Err(error) = mcp::maintain(&maintain_state).await {
                    tracing::warn!(message = %error.public_message(), "agent login cleanup failed");
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    });
    let publish_state = state.clone();
    tokio::spawn(async move {
        if let Ok(Some(id)) = publish_state.self_server_id().await {
            if let Err(error) = routes::catalog::probe(&publish_state, id).await {
                tracing::warn!(message = %error.public_message(), "local Docker probe failed");
            }
            if let Err(error) = publish::publish_server(&publish_state, id).await {
                tracing::warn!(message = %error.public_message(), "startup publish failed");
            }
        }
    });
    let watch_state = state.clone();
    let other_primary_online: bool = sqlx::query_scalar(
        "SELECT EXISTS( \
            SELECT 1 FROM servers \
            WHERE kind IN ('local', 'primary') \
              AND id <> $1 \
              AND status = 'online' \
              AND last_heartbeat_at > now() - INTERVAL '45 seconds' \
        )",
    )
    .bind(self_server_id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(false);
    if !other_primary_online {
        match backup::recover_interrupted(&state.pool).await {
            Ok((0, 0, 0)) => {}
            Ok((runs, panel_v, storage_v)) => tracing::info!(
                runs,
                panel_verifications = panel_v,
                storage_verifications = storage_v,
                "recovered interrupted backup tasks from previous run"
            ),
            Err(error) => tracing::warn!(%error, "could not recover interrupted backup tasks"),
        }
    }
    let backup_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            if !backup_state.is_cluster_leader() {
                continue;
            }
            match backup::schedule_once(&backup_state).await {
                Ok(0) => {}
                Ok(started) => tracing::info!(started, "scheduled backups started"),
                Err(error) => tracing::warn!(%error, "backup scheduler query failed"),
            }
        }
    });
    let build_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            loop {
                match build_queue::dispatch_once(&build_state).await {
                    Ok(true) => tracing::debug!("build queue claimed a job"),
                    Ok(false) => break,
                    Err(error) => {
                        tracing::warn!(message = %error.public_message(), "build queue failed");
                        break;
                    }
                }
            }
        }
    });
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            if !watch_state.is_cluster_leader() {
                continue;
            }
            if let Err(error) = deploy::watch_once(&watch_state).await {
                tracing::warn!(%error, "image watch query failed");
            }
        }
    });
    if let Some(agent_addr) = state.config.agent_bind {
        let agent_listener = TcpListener::bind(agent_addr)
            .await
            .with_context(|| format!("bind agent listener {agent_addr}"))?;
        let agent_state = state.clone();
        tokio::spawn(async move {
            if let Err(error) = agent::serve(agent_state, agent_listener).await {
                tracing::error!(error = %format!("{error:#}"), "agent listener stopped");
            }
        });
    }
    update::spawn_background(state.clone());
    let app = router(state);
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    let bound = listener.local_addr().context("local address")?;
    tracing::info!(%bound, "dymini-panel control plane listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("http server")?;
    tracing::info!("dymini-panel control plane stopped");
    Ok(())
}

/// Start the log writer and the local container log collector.
pub fn start_log_pipeline(state: &AppState) {
    tokio::spawn(state.logs.clone().run_writer(state.pool.clone()));
    tokio::spawn(logs::collector::run(state.clone()));
}

/// Start metrics sampling, alert evaluation, rollups, and notification delivery.
pub fn start_monitoring(state: &AppState) {
    tokio::spawn(monitor::run(state.clone()));
    tokio::spawn(monitor::databases::run(state.clone()));
    tokio::spawn(routes::host_health::run(state.clone()));
    let notify_state = state.clone();
    tokio::spawn(async move {
        loop {
            if notify_state.is_cluster_leader() {
                if let Err(error) = monitor::notify::deliver_once(
                    &notify_state.pool,
                    &notify_state.cipher,
                    notify_state.config.notification_allow_private,
                )
                .await
                {
                    tracing::warn!(%error, "notification delivery query failed");
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
    let rollup_state = state.clone();
    tokio::spawn(async move {
        let mut last_retention: Option<std::time::Instant> = None;
        loop {
            if rollup_state.is_cluster_leader() {
                if let Err(error) =
                    monitor::rollup::rollup_once(&rollup_state.pool, chrono::Utc::now()).await
                {
                    tracing::warn!(%error, "metrics rollup failed");
                }
                if last_retention
                    .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(3600))
                {
                    last_retention = Some(std::time::Instant::now());
                    if let Err(error) = monitor::rollup::retention_once(&rollup_state.pool).await {
                        tracing::warn!(%error, "metrics retention failed");
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
}

/// Highest schema migration this binary applies.
pub fn known_migration() -> i64 {
    db::known_migration()
}

/// Restore a panel backup into an empty database before the panel starts.
pub async fn restore_panel(options: RestoreOptions) -> anyhow::Result<RestoreReport> {
    panel::restore(options).await
}

/// Write an encrypted panel backup to `out`, or to stdout when `out` is `-`.
/// Returns the number of bytes written.
pub async fn backup_panel(
    config: &Config,
    passphrase: &str,
    include_history: bool,
    out: &std::path::Path,
) -> anyhow::Result<u64> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let pool = db::connect(config).await?;
    let archive = panel::archive(&pool, config, include_history)
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let mut stream =
        panel::seal(archive, passphrase).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let mut writer: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>> =
        if out == std::path::Path::new("-") {
            Box::pin(tokio::io::stdout())
        } else {
            Box::pin(
                {
                    let mut o = tokio::fs::OpenOptions::new();
                    #[cfg(unix)]
                    o.mode(0o600);
                    o
                }
                .write(true)
                .create(true)
                .truncate(true)
                .open(out)
                .await
                .with_context(|| format!("create {}", out.display()))?,
            )
        };
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| anyhow::anyhow!(error.to_string()))?;
        writer.write_all(&chunk).await?;
        written += chunk.len() as u64;
    }
    writer.flush().await?;
    writer.shutdown().await?;
    pool.close().await;
    Ok(written)
}

/// The OpenAPI document as pretty JSON, used to generate frontend types.
pub fn openapi_json() -> String {
    openapi::document()
        .to_pretty_json()
        .expect("OpenAPI document serializes")
}

/// HTTP router. Additional route groups are nested here as features land.
pub fn router(state: AppState) -> axum::Router {
    let api = axum::Router::new()
        .merge(routes::health::router())
        .merge(routes::account::router())
        .merge(routes::access::router())
        .merge(routes::security::router())
        .merge(routes::cloudflare::router())
        .merge(routes::cluster::router())
        .merge(routes::catalog::router())
        .merge(routes::builders::router())
        .merge(routes::edge::router())
        .merge(routes::panel_ssl::router())
        .merge(routes::git::router())
        .merge(routes::github_app::router())
        .merge(routes::github_repos::router())
        .merge(routes::databases::router())
        .merge(routes::db_console::router())
        .merge(routes::compose_databases::router())
        .merge(routes::compose_database_extraction::router())
        .merge(routes::database_inventory::router())
        .merge(routes::host_health::router())
        .merge(routes::s3_admin::router())
        .merge(routes::backups::router())
        .merge(routes::images::router())
        .merge(routes::image_overview::router())
        .merge(routes::stacks::router())
        .merge(routes::static_pages::router())
        .merge(routes::plugins::router())
        .merge(routes::cache::router())
        .merge(routes::logs::router())
        .merge(routes::monitoring::router())
        .merge(routes::agents::router())
        .merge(routes::system::router())
        .merge(routes::panel_backups::router())
        .merge(routes::load::router())
        .merge(routes::updates::router())
        .merge(routes::docs::router())
        .merge(routes::mcp::router());
    let mcp_api = api.clone();
    axum::Router::new()
        .merge(api)
        .nest("/mcp", mcp_api)
        .merge(mcp::router())
        .merge(
            utoipa_swagger_ui::SwaggerUi::new("/api/docs")
                .url("/api/openapi.json", openapi::document()),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            mcp::gate,
        ))
        .layer(axum::middleware::from_fn_with_state(
            shed::Shed::new(state.credentials.clone()),
            shed::middleware,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            security::middleware,
        ))
        .with_state(state.clone())
        .fallback(embed::spa)
        .layer(axum::middleware::from_fn_with_state(
            state,
            cloudflare::enforce_access,
        ))
}

/// Origin for static routes. It never serves the panel, including unknown hosts.
pub fn static_page_router(state: AppState) -> axum::Router {
    axum::Router::new()
        .fallback(static_pages::serve)
        .with_state(state)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to listen for ctrl-c");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => tracing::error!(%error, "failed to listen for sigterm"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutdown signal received");
}
