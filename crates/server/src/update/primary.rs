//! The shared database is the queue. Only the addressed process can claim its
//! row. No peer URL, forwarded browser credentials or remote Docker API.
use super::*;
use dymini_panel_core::VERSION;

#[derive(Serialize, ToSchema)]
pub struct PrimaryUpdateStarted {
    pub history_id: Uuid,
    /// One-time Docker host command for versions predating the queue worker.
    pub bootstrap_command: Option<String>,
}

pub(super) fn older(version: &str, target: &str) -> bool {
    matches!((parse_version(version), parse_version(target)), (Ok(from), Ok(to)) if from < to)
}

pub(super) fn needs_bootstrap(version: &str) -> bool {
    older(version, "0.31.0")
}

/// Serialize the final availability check and insert across dashboard instances.
pub(super) async fn reserve(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, ApplyError> {
    let mut tx = pool.begin().await.map_err(db_error)?;
    sqlx::query("SELECT pg_advisory_xact_lock(782645001)")
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    if running_update(&mut *tx).await? {
        return Err(ApplyError::Conflict("an update is already running".into()));
    }
    Ok(tx)
}

pub async fn queue(
    state: &AppState,
    node: Uuid,
    actor: Uuid,
) -> Result<PrimaryUpdateStarted, ApplyError> {
    let _guard = state.updates.try_start()?;
    if state.self_server_id().await.map_err(db_error)? == Some(node) {
        return Err(ApplyError::Conflict(
            "use the local panel update for this node".into(),
        ));
    }
    let from: Option<String> = sqlx::query_scalar(
        "SELECT cluster_version FROM servers WHERE id = $1 AND kind IN ('local','primary')
         AND status = 'online' AND last_heartbeat_at > now() - interval '45 seconds'
         AND cluster_version IS NOT NULL",
    )
    .bind(node)
    .fetch_optional(&state.pool)
    .await
    .map_err(db_error)?;
    let from = from.filter(|v| older(v, VERSION)).ok_or_else(|| {
        ApplyError::Conflict("select an online primary running an older version".into())
    })?;
    let manifest = fetch_running_release(state).await.ok_or_else(|| {
        ApplyError::Conflict(
            "could not verify the signed release for this dashboard version".into(),
        )
    })?;
    let id = Uuid::new_v4();
    let bootstrap_command = if needs_bootstrap(&from) {
        let image = &manifest.images.panel;
        if image.starts_with('-') {
            return Err(ApplyError::Conflict("invalid release image".into()));
        }
        Some(format!("docker run --rm -v /var/run/docker.sock:/var/run/docker.sock '{image}' bootstrap-primary {id}"))
    } else {
        None
    };
    let mut tx = reserve(&state.pool).await?;
    // A NULL manifest denotes an unclaimed targeted update. The receiver
    // independently verifies the release before filling it in exactly once.
    let logs = match &bootstrap_command {
        Some(cmd) => format!("Run once on the selected Docker host within 15 minutes:\n{cmd}\n"),
        None => "Waiting for the selected primary to claim the update.\n".to_owned(),
    };
    let result = sqlx::query(
        "INSERT INTO update_history (id,component,server_id,from_version,to_version,status,logs,created_by)
         SELECT $1,'panel',id,cluster_version,$2,'running',$3,$4 FROM servers
         WHERE id=$5 AND kind IN ('local','primary') AND cluster_version=$6
         AND status='online' AND last_heartbeat_at > now() - interval '45 seconds'")
        .bind(id)
        .bind(VERSION)
        .bind(logs)
        .bind(actor)
        .bind(node)
        .bind(&from)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    if result.rows_affected() != 1 {
        return Err(ApplyError::Conflict(
            "primary changed while checking the release".into(),
        ));
    }
    tx.commit().await.map_err(db_error)?;
    Ok(PrimaryUpdateStarted {
        history_id: id,
        bootstrap_command,
    })
}

async fn verified_target(
    state: &AppState,
    target: &str,
) -> anyhow::Result<(ReleaseManifest, serde_json::Value)> {
    let expected = parse_version(target)?;
    let key = state
        .config
        .update_public_key
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no release signing key"))?;
    let repo = crate::db::load_panel_settings(&state.pool)
        .await?
        .github_repo;
    anyhow::ensure!(valid_repo(&repo), "invalid release repository");
    let client = http_client()?;
    let release = fetch_release_for_version(&client, &state.config, &repo, &expected)
        .await?
        .ok_or_else(|| anyhow::anyhow!("target release unavailable"))?;
    Ok(verify_assets(&client, &release, key, &expected).await?)
}

pub async fn receive(state: &AppState, bootstrap: Option<Uuid>) -> anyhow::Result<bool> {
    let Some(node) = state.self_server_id().await? else {
        return Ok(false);
    };
    let job: Option<(Uuid, String, String)> = sqlx::query_as(
        "SELECT h.id,h.from_version,h.to_version FROM update_history h JOIN servers s ON s.id=h.server_id
         WHERE h.server_id=$1 AND h.component='panel' AND h.status='running' AND h.manifest IS NULL
         AND h.started_at > now() - interval '15 minutes' AND ($2::uuid IS NULL OR h.id=$2)
         AND s.kind IN ('local','primary') AND s.cluster_version=h.from_version
         ORDER BY h.started_at LIMIT 1")
        .bind(node).bind(bootstrap).fetch_optional(&state.pool).await?;
    let Some((id, from, to)) = job else {
        return Ok(false);
    };
    let _guard = state.updates.try_start()?;
    let verified = async {
        anyhow::ensure!(older(&from, &to), "refusing a non-upgrade");
        if bootstrap.is_some() {
            anyhow::ensure!(
                to == VERSION && needs_bootstrap(&from),
                "incorrect bootstrap version"
            );
        } else {
            anyhow::ensure!(from == VERSION, "the primary version changed");
        }
        verified_target(state, &to).await
    }
    .await;
    let (manifest, raw) = match verified {
        Ok(pair) => pair,
        Err(err) => {
            sqlx::query(
                "UPDATE update_history SET status='failed', finished_at=now(), logs=logs || $2
                WHERE id=$1 AND status='running' AND manifest IS NULL",
            )
            .bind(id)
            .bind(format!("Cannot verify primary update: {err}\n"))
            .execute(&state.pool)
            .await?;
            return Err(err);
        }
    };
    let claimed = sqlx::query(
        "UPDATE update_history SET manifest=$2, logs=logs || 'Release verified by primary.' || chr(10)
        WHERE id=$1 AND server_id=$3 AND component='panel' AND status='running' AND manifest IS NULL
        AND started_at > now() - interval '15 minutes' AND from_version=$4 AND to_version=$5")
        .bind(id)
        .bind(raw)
        .bind(node)
        .bind(&from)
        .bind(&to)
        .execute(&state.pool)
        .await?;
    if claimed.rows_affected() == 0 {
        return Ok(false);
    }
    let result = match apply_blocker(state).await {
        Some(reason) => Err(Error::Node(reason)),
        None => prepare_panel(state, id, &manifest, &from).await,
    };
    if let Err(err) = result {
        finish(&state.pool, id, "failed", &err.to_string()).await;
        events::record(
            &state.pool,
            Event::critical("update.failed", "Primary update failed")
                .server(node)
                .message(err.to_string()),
        )
        .await;
        return Err(err.into());
    }
    Ok(true)
}

pub(super) fn spawn(state: AppState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            // During a rolling upgrade the elected leader may predate this
            // worker. The conditional update is safe to run on every primary.
            if let Err(error) = sqlx::query(
                "UPDATE update_history SET status='failed', finished_at=now(),
                 logs=logs || 'Primary update request timed out.' || chr(10)
                 WHERE component='panel' AND server_id IS NOT NULL AND status='running'
                 AND ((manifest IS NULL AND started_at <= now() - interval '15 minutes')
                     OR started_at <= now() - interval '1 hour')",
            )
            .execute(&state.pool)
            .await
            {
                tracing::warn!(%error, "could not expire primary update requests");
            }
            if let Err(error) = receive(&state, None).await {
                tracing::warn!(%error, "primary update worker failed");
            }
        }
    });
}

/// Old peers have no queue worker. Use the pinned release to start just that
/// worker with the original panel's networks and mounts, without exporting secrets.
pub async fn bootstrap_primary(id: Uuid) -> anyhow::Result<()> {
    let driver = dymini_panel_node::LocalDriver::connect("/var/lib/dymini-panel", None);
    let container = std::env::var("HOSTNAME")?;
    let image = driver
        .container_image(&container)
        .await?
        .ok_or_else(|| anyhow::anyhow!("run in the signed panel image"))?;
    dymini_panel_core::validate_pinned_image(&image)?;
    driver
        .run_clone(
            "dymini-panel",
            "dymini-panel-primary-bootstrap",
            &image,
            vec!["receive-primary".into(), id.to_string()],
        )
        .await?;
    eprintln!("Worker started. Check System → Updates for progress.");
    Ok(())
}

pub async fn receive_primary(config: Config, id: Uuid) -> anyhow::Result<()> {
    crate::agent::install_crypto_provider();
    let state = AppState::new(crate::db::connect(&config).await?, config);
    anyhow::ensure!(
        receive(&state, Some(id)).await?,
        "no pending update for this primary and request"
    );
    Ok(())
}
