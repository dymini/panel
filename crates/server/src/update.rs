//! Self-update from signed GitHub releases.
//!
//! * [`check`] reads the repository's releases, picks the newest one for the
//!   configured channel, and verifies its minisign-signed `SHA256SUMS` and the
//!   `release.json` it lists. Only a verified manifest can be applied.
//! * [`apply_panel`] takes an encrypted local backup, pulls the panel image by
//!   digest, and starts a one-off updater container from it. The updater
//!   ([`run_updater`]) swaps the `dymini-panel` container, waits for the new panel to
//!   report the new version, and otherwise restores the database from the
//!   backup and restarts the previous container.
//! * [`update_components`] brings every server's agent and cache to the panel's
//!   version: agents get their binary over the session, caches are recreated
//!   from the release's pinned image with a health check and rollback.

pub mod primary;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Timelike, Utc};
use dymini_panel_core::{
    in_maintenance_window, is_security_update, newer_releases, notes_mention_security,
    parse_version, verify_release, ByteStream, Error, GithubRelease, NodeDriver, ReadyProbe,
    ReleaseManifest, ReplaceContainer, UpdateChannel, CACHE_CONTAINER, RELEASE_MANIFEST,
    RELEASE_SIGNATURE, RELEASE_SUMS,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::driver::remote::RemoteHandle;
use crate::events::{self, Event};
use crate::state::AppState;
use crate::{panel, Config};

const MAX_ASSET_BYTES: usize = 4 * 1024 * 1024;
/// Release notes kept per release, and how many unreleased-here releases are listed.
const MAX_NOTES_CHARS: usize = 8_000;
const MAX_PENDING_RELEASES: usize = 10;
const UPDATER_CONTAINER: &str = "dymini-panel-updater";
const KEEP_PRE_UPDATE_BACKUPS: usize = 3;
const PANEL_READY_TIMEOUT: Duration = Duration::from_secs(180);
const AGENT_RETURN_TIMEOUT: Duration = Duration::from_secs(150);
const CACHE_ADMIN_PORT: u16 = 9090;
const RUNNING_MANIFEST_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Default)]
struct RunningManifestCache {
    manifest: Option<ReleaseManifest>,
    failed_at: Option<tokio::time::Instant>,
}

/// Serializes panel updates and component rollouts within one process.
#[derive(Default)]
pub struct Updates {
    lock: Arc<tokio::sync::Mutex<()>>,
    running_manifest: Arc<tokio::sync::RwLock<RunningManifestCache>>,
}

impl Updates {
    fn try_start(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, ApplyError> {
        self.lock
            .clone()
            .try_lock_owned()
            .map_err(|_| ApplyError::Conflict("an update is already running".into()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReleaseInfo {
    pub version: String,
    pub name: Option<String>,
    pub notes: Option<String>,
    pub published_at: Option<String>,
    pub html_url: Option<String>,
    /// `security` for a patch release of the installed version (only security and
    /// bug fixes), `feature` for anything newer.
    #[serde(default = "feature_kind")]
    pub kind: String,
    /// The notes have a Security section.
    #[serde(default)]
    pub security_fixes: bool,
}

fn feature_kind() -> String {
    "feature".into()
}

/// Which update to install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpdateTrack {
    /// The newest release, features included.
    #[default]
    Latest,
    /// The newest patch release of the installed version: no new features.
    Security,
}

/// A security update that installs without moving to a new feature release.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SecurityUpdate {
    pub release: ReleaseInfo,
    /// Every patch release up to `release`, oldest first, `release` included.
    pub pending: Vec<ReleaseInfo>,
    /// The signature and checksums of `release` were verified.
    pub verified: bool,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(ignore)]
    pub manifest: Option<ReleaseManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(ignore)]
    pub raw_manifest: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateCheck {
    pub checked_at: DateTime<Utc>,
    pub current: String,
    pub channel: String,
    /// Newest release above the current version, if any.
    pub latest: Option<ReleaseInfo>,
    /// Every release between the installed version and `latest`, oldest first,
    /// `latest` included: what an update installs, with each release's notes.
    #[serde(default)]
    pub pending: Vec<ReleaseInfo>,
    /// The latest release's signature and checksums were verified.
    pub verified: bool,
    /// Newest patch release of the installed version, if any. The same release as
    /// `latest` when nothing newer adds features.
    #[serde(default)]
    pub security: Option<SecurityUpdate>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(ignore)]
    pub manifest: Option<ReleaseManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(ignore)]
    pub raw_manifest: Option<serde_json::Value>,
}

impl UpdateCheck {
    pub fn public(mut self) -> Self {
        if let Some(security) = &mut self.security {
            security.manifest = None;
            security.raw_manifest = None;
        }
        self.manifest = None;
        self.raw_manifest = None;
        self
    }
}

pub(crate) fn http_client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .user_agent(format!("dymini-panel/{}", dymini_panel_core::VERSION))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| Error::Node(format!("http client: {error}")))
}

pub(crate) async fn fetch(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, Error> {
    let response = client
        .get(url)
        .header("accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| Error::Node(format!("GET {url}: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Node(format!("GET {url}: {status}")));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ASSET_BYTES as u64)
    {
        return Err(Error::Node(format!("{url} is too large")));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| Error::Node(format!("GET {url}: {error}")))?;
        if body.len() + chunk.len() > MAX_ASSET_BYTES {
            return Err(Error::Node(format!("{url} is too large")));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let ok = |part: Option<&str>| {
        part.is_some_and(|p| {
            !p.is_empty()
                && p.len() <= 100
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
    };
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

/// Look for a newer release and verify it. The result is stored either way.
pub async fn check(state: &AppState) -> Result<UpdateCheck, Error> {
    let settings = crate::db::load_panel_settings(&state.pool)
        .await
        .map_err(|error| Error::Node(format!("{error:#}")))?;
    let channel = UpdateChannel::parse(&settings.update_channel)?;
    let outcome = discover(&state.config, &settings.github_repo, channel).await;
    let check = match outcome {
        Ok(check) => check,
        Err(error) => UpdateCheck {
            checked_at: Utc::now(),
            current: dymini_panel_core::VERSION.into(),
            channel: channel.as_str().into(),
            latest: None,
            pending: Vec::new(),
            verified: false,
            security: None,
            error: Some(error.to_string()),
            manifest: None,
            raw_manifest: None,
        },
    };
    let stored = serde_json::to_value(&check).unwrap_or_default();
    sqlx::query!(
        r#"
        UPDATE panel_settings
        SET update_checked_at = $1, update_last_check = $2, updated_at = now()
        WHERE id = TRUE
        "#,
        check.checked_at,
        stored,
    )
    .execute(&state.pool)
    .await
    .map_err(|error| Error::Node(format!("store the update check: {error}")))?;
    Ok(check)
}

async fn discover(
    config: &Config,
    repo: &str,
    channel: UpdateChannel,
) -> Result<UpdateCheck, Error> {
    if !valid_repo(repo) {
        return Err(Error::Validation(format!(
            "update repository '{repo}' is not owner/name"
        )));
    }
    let client = http_client()?;
    let url = format!(
        "{}/repos/{repo}/releases?per_page=100",
        config.update_api_url
    );
    let releases: Vec<GithubRelease> = serde_json::from_slice(&fetch(&client, &url).await?)
        .map_err(|error| Error::Node(format!("GitHub releases: {error}")))?;
    let current = parse_version(dymini_panel_core::VERSION)?;
    let mut check = UpdateCheck {
        checked_at: Utc::now(),
        current: dymini_panel_core::VERSION.into(),
        channel: channel.as_str().into(),
        latest: None,
        pending: Vec::new(),
        verified: false,
        security: None,
        error: None,
        manifest: None,
        raw_manifest: None,
    };
    let newer = newer_releases(&releases, &current, channel);
    let Some((release, version)) = newer.last() else {
        return Ok(check);
    };
    let info = |release: &GithubRelease, version: &semver::Version| ReleaseInfo {
        version: version.to_string(),
        name: release.name.clone(),
        notes: release
            .body
            .as_ref()
            .map(|body| body.chars().take(MAX_NOTES_CHARS).collect()),
        published_at: release.published_at.clone(),
        html_url: release.html_url.clone(),
        kind: if is_security_update(&current, version) {
            "security".into()
        } else {
            feature_kind()
        },
        security_fixes: release.body.as_deref().is_some_and(notes_mention_security),
    };
    check.latest = Some(info(release, version));
    check.pending = newest_infos(
        newer
            .iter()
            .map(|(release, version)| info(release, version)),
    );
    let patches: Vec<_> = newer
        .iter()
        .filter(|(_, version)| is_security_update(&current, version))
        .collect();
    let mut security = patches.last().map(|(release, version)| SecurityUpdate {
        release: info(release, version),
        pending: newest_infos(
            patches
                .iter()
                .map(|(release, version)| info(release, version)),
        ),
        verified: false,
        error: None,
        manifest: None,
        raw_manifest: None,
    });
    let Some(key) = config.update_public_key.as_deref() else {
        check.error = Some(
            "this build has no release signing key (DYMINI_PANEL_UPDATE_PUBKEY), so releases cannot be verified or applied"
                .into(),
        );
        if let Some(security) = &mut security {
            security.error.clone_from(&check.error);
        }
        check.security = security;
        return Ok(check);
    };
    match verify_assets(&client, release, key, version).await {
        Ok((manifest, raw)) => {
            check.verified = true;
            check.manifest = Some(manifest);
            check.raw_manifest = Some(raw);
        }
        Err(error) => check.error = Some(error.to_string()),
    }
    if let (Some(security), Some((patch, patch_version))) = (&mut security, patches.last()) {
        if patch_version == version {
            security.verified = check.verified;
            security.error.clone_from(&check.error);
            security.manifest.clone_from(&check.manifest);
            security.raw_manifest.clone_from(&check.raw_manifest);
        } else {
            match verify_assets(&client, patch, key, patch_version).await {
                Ok((manifest, raw)) => {
                    security.verified = true;
                    security.manifest = Some(manifest);
                    security.raw_manifest = Some(raw);
                }
                Err(error) => security.error = Some(error.to_string()),
            }
        }
    }
    check.security = security;
    Ok(check)
}

/// The newest entries of a list that is oldest first, in the same order.
fn newest_infos(releases: impl DoubleEndedIterator<Item = ReleaseInfo>) -> Vec<ReleaseInfo> {
    let mut kept: Vec<_> = releases.rev().take(MAX_PENDING_RELEASES).collect();
    kept.reverse();
    kept
}

async fn verify_assets(
    client: &reqwest::Client,
    release: &GithubRelease,
    key: &str,
    version: &semver::Version,
) -> Result<(ReleaseManifest, serde_json::Value), Error> {
    let asset = |name: &str| {
        release
            .asset(name)
            .ok_or_else(|| Error::Validation(format!("release {} has no {name}", release.tag_name)))
    };
    let sums = fetch(client, &asset(RELEASE_SUMS)?.browser_download_url).await?;
    let signature = fetch(client, &asset(RELEASE_SIGNATURE)?.browser_download_url).await?;
    let manifest_bytes = fetch(client, &asset(RELEASE_MANIFEST)?.browser_download_url).await?;
    let signature = String::from_utf8(signature)
        .map_err(|_| Error::Validation("release signature is not text".into()))?;
    let (manifest, _) = verify_release(key, &sums, &signature, &manifest_bytes, version)?;
    let raw: serde_json::Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| Error::Validation(format!("release.json is not JSON: {error}")))?;
    Ok((manifest, raw))
}

/// The stored result of the last check.
pub async fn last_check(pool: &PgPool) -> Result<Option<UpdateCheck>, sqlx::Error> {
    let value =
        sqlx::query_scalar!(r#"SELECT update_last_check FROM panel_settings WHERE id = TRUE"#)
            .fetch_one(pool)
            .await?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

pub async fn last_public_check(pool: &PgPool) -> Result<Option<UpdateCheck>, sqlx::Error> {
    Ok(last_check(pool).await?.map(UpdateCheck::public))
}

/// Why the panel cannot replace itself, if it cannot.
pub async fn apply_blocker(state: &AppState) -> Option<String> {
    if state.config.update_public_key.is_none() {
        return Some("this build has no release signing key (DYMINI_PANEL_UPDATE_PUBKEY)".into());
    }
    match state
        .local_driver
        .container_image(&state.config.self_container)
        .await
    {
        Ok(Some(_)) => None,
        Ok(None) => Some(format!(
            "the panel is not running in a Docker container named '{}'; update it by running install.sh with --version",
            state.config.self_container
        )),
        Err(error) => Some(format!("Docker is not reachable: {error}")),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Failed(#[from] Error),
}

/// Start a panel update to the newest verified release of `track`. Returns its history id.
pub async fn apply_panel(
    state: &AppState,
    actor: Option<Uuid>,
    track: UpdateTrack,
) -> Result<Uuid, ApplyError> {
    let guard = state.updates.try_start()?;
    if let Some(reason) = apply_blocker(state).await {
        return Err(ApplyError::Conflict(reason));
    }
    if running_update(&state.pool).await? {
        return Err(ApplyError::Conflict("an update is already running".into()));
    }
    let check = check(state).await?;
    let (release, manifest, raw_manifest, error) = match track {
        UpdateTrack::Latest => (
            check.latest,
            check.manifest,
            check.raw_manifest,
            check.error,
        ),
        UpdateTrack::Security => match check.security {
            Some(s) => (Some(s.release), s.manifest, s.raw_manifest, s.error),
            None => (
                None,
                None,
                None,
                check.error.filter(|_| check.latest.is_none()),
            ),
        },
    };
    let (Some(release), Some(manifest)) = (release, manifest) else {
        return Err(ApplyError::Conflict(match (error, track) {
            (Some(error), _) => format!("no verified release to apply: {error}"),
            (None, UpdateTrack::Latest) => "the panel is already on the newest release".into(),
            (None, UpdateTrack::Security) => {
                "there is no security update for the installed version".into()
            }
        }));
    };
    let manifest_json =
        raw_manifest.unwrap_or_else(|| serde_json::to_value(&manifest).unwrap_or_default());
    let mut tx = primary::reserve(&state.pool).await?;
    let id = sqlx::query_scalar!(
        r#"
        INSERT INTO update_history (component, from_version, to_version, status, logs, manifest, created_by)
        VALUES ('panel', $1, $2, 'running', '', $3, $4)
        RETURNING id
        "#,
        dymini_panel_core::VERSION,
        release.version,
        manifest_json,
        actor,
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    let state = state.clone();
    tokio::spawn(async move {
        let _held = guard;
        if let Err(error) = prepare_panel(&state, id, &manifest, dymini_panel_core::VERSION).await {
            finish(&state.pool, id, "failed", &format!("{error}\n")).await;
            events::record(
                &state.pool,
                Event::critical("update.failed", "Panel update failed").message(error.to_string()),
            )
            .await;
        }
    });
    Ok(id)
}

async fn running_update<'a>(
    pool: impl sqlx::Executor<'a, Database = sqlx::Postgres>,
) -> Result<bool, Error> {
    sqlx::query_scalar!(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM update_history
            WHERE status = 'running' AND started_at > now() - INTERVAL '1 hour'
        ) AS "running!"
        "#
    )
    .fetch_one(pool)
    .await
    .map_err(db_error)
}

fn db_error(error: sqlx::Error) -> Error {
    Error::Node(format!("database: {error}"))
}

async fn append_log(pool: &PgPool, id: Uuid, line: &str) {
    let mut line = line.trim_end().to_owned();
    line.push('\n');
    let _ = sqlx::query!(
        r#"UPDATE update_history SET logs = right(logs || $2, 200000) WHERE id = $1"#,
        id,
        line,
    )
    .execute(pool)
    .await;
}

async fn finish(pool: &PgPool, id: Uuid, status: &str, line: &str) {
    if !line.is_empty() {
        append_log(pool, id, line).await;
    }
    let _ = sqlx::query!(
        r#"UPDATE update_history SET status = $2, finished_at = now() WHERE id = $1"#,
        id,
        status,
    )
    .execute(pool)
    .await;
}

/// Passphrase of the local pre-update backups: the master key, which already
/// sits next to them on this host.
fn local_backup_passphrase(config: &Config) -> String {
    hex::encode(config.master_key())
}

fn updates_dir(config: &Config) -> PathBuf {
    config.data_dir.join("updates")
}

/// Backup, pull, and hand over to the updater container.
async fn prepare_panel(
    state: &AppState,
    id: Uuid,
    manifest: &ReleaseManifest,
    from: &str,
) -> Result<(), Error> {
    let pool = &state.pool;
    append_log(
        pool,
        id,
        &format!("updating the panel from {} to {}", from, manifest.version),
    )
    .await;
    let migration = panel::applied_migration(pool).await?;
    let backup = write_pre_update_backup(state).await?;
    append_log(
        pool,
        id,
        &format!(
            "backup written to {} (schema {migration})",
            backup.display()
        ),
    )
    .await;
    append_log(pool, id, &format!("pulling {}", manifest.images.panel)).await;
    state
        .local_driver
        .pull_image(&manifest.images.panel, None)
        .await?;
    let command = vec![
        "self-update".to_owned(),
        "--container".to_owned(),
        state.config.self_container.clone(),
        "--image".to_owned(),
        manifest.images.panel.clone(),
        "--history".to_owned(),
        id.to_string(),
        "--backup".to_owned(),
        backup.display().to_string(),
        "--from-version".to_owned(),
        from.to_owned(),
        "--to-version".to_owned(),
        manifest.version.clone(),
        "--migration".to_owned(),
        migration.to_string(),
    ];
    state
        .local_driver
        .run_clone(
            &state.config.self_container,
            UPDATER_CONTAINER,
            &manifest.images.panel,
            command,
        )
        .await?;
    append_log(pool, id, "started the updater; the panel restarts shortly").await;
    Ok(())
}

async fn write_pre_update_backup(state: &AppState) -> Result<PathBuf, Error> {
    let dir = updates_dir(&state.config);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|error| Error::Node(format!("create {}: {error}", dir.display())))?;
    #[cfg(unix)]
    std::fs::set_permissions(
        &dir,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
    )
    .map_err(|error| Error::Node(format!("protect {}: {error}", dir.display())))?;
    let path = dir.join(format!(
        "pre-update-{}-{}.tar.zst.enc",
        dymini_panel_core::VERSION,
        Utc::now().format("%Y%m%d-%H%M%S")
    ));
    let archive = panel::archive(&state.pool, &state.config, false).await?;
    let mut stream = panel::seal(archive, &local_backup_passphrase(&state.config))?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts
        .open(&path)
        .await
        .map_err(|error| Error::Node(format!("create {}: {error}", path.display())))?;
    while let Some(chunk) = stream.next().await {
        file.write_all(&chunk?)
            .await
            .map_err(|error| Error::Node(format!("write the backup: {error}")))?;
    }
    file.sync_all()
        .await
        .map_err(|error| Error::Node(format!("write the backup: {error}")))?;
    prune_backups(&dir);
    Ok(path)
}

fn prune_backups(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("pre-update-") && name.ends_with(".enc"))
        })
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(KEEP_PRE_UPDATE_BACKUPS);
    for path in backups.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

/// Arguments of `dymini-panel-server self-update`, which runs in the updater container.
#[derive(Debug, Clone)]
pub struct UpdaterArgs {
    pub container: String,
    pub image: String,
    pub history: Uuid,
    pub backup: PathBuf,
    pub from_version: String,
    pub to_version: String,
    pub migration: i64,
}

/// Swap the panel container, check the new version answers, and roll back if not.
pub async fn run_updater(config: Config, args: UpdaterArgs) -> anyhow::Result<bool> {
    let pool = crate::db::connect(&config).await?;
    let driver =
        dymini_panel_node::LocalDriver::connect(&config.data_dir, config.docker_socket.as_deref());
    let id = args.history;
    // A targeted upgrade joins a schema already used by another primary.
    // Its rollback must never replace the cluster's shared database.
    let targeted: bool = sqlx::query_scalar(
        "SELECT server_id IS NOT NULL FROM update_history
         WHERE id=$1 AND component='panel' AND status='running'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    // Give the old panel a moment to answer the request that started the update.
    tokio::time::sleep(Duration::from_secs(2)).await;
    append_log(
        &pool,
        id,
        &format!("updater {} started", dymini_panel_core::VERSION),
    )
    .await;
    let swap = match driver
        .swap_control_plane(&args.container, &args.image)
        .await
    {
        Ok(swap) => swap,
        Err(error) => {
            finish(
                &pool,
                id,
                "failed",
                &format!("could not start the new panel: {error}; the previous container was kept"),
            )
            .await;
            return Ok(false);
        }
    };
    append_log(
        &pool,
        id,
        &format!("started {} on {}", swap.name, swap.image),
    )
    .await;
    let probe = ReadyProbe::Exec {
        command: vec![
            "wget".into(),
            "-qO-".into(),
            format!("http://127.0.0.1:{}/api/health", config.bind.port()),
        ],
        expect: Some(format!("\"version\":\"{}\"", args.to_version)),
    };
    match driver
        .wait_ready(&swap.name, &probe, PANEL_READY_TIMEOUT)
        .await
    {
        Ok(()) => {
            if let Err(error) = driver.finish_swap(&swap).await {
                append_log(
                    &pool,
                    id,
                    &format!("could not remove {}: {error}", swap.previous),
                )
                .await;
            }
            finish(
                &pool,
                id,
                "succeeded",
                &format!("panel {} is healthy", args.to_version),
            )
            .await;
            events::record(
                &pool,
                Event::info(
                    "update.succeeded",
                    format!("Panel updated to {}", args.to_version),
                ),
            )
            .await;
            Ok(true)
        }
        Err(reason) => {
            append_log(&pool, id, &format!("{reason}; rolling back")).await;
            let output = driver
                .container_logs(&swap.name, 60)
                .await
                .unwrap_or_default();
            let _ = driver.stop_container(&swap.name, 30).await;
            pool.close().await;
            let restored = if targeted {
                Ok(None)
            } else {
                restore_if_migrated(&config, &args).await
            };
            let reverted = driver.revert_swap(&swap).await;
            let pool = crate::db::connect(&config).await?;
            let mut log = format!("--- last output of {} ---\n{output}\n", args.to_version);
            match &restored {
                Ok(Some(_)) => log.push_str("restored the database from the pre-update backup\n"),
                Ok(None) if targeted => log.push_str("shared database left untouched\n"),
                Ok(None) => log.push_str("the schema was unchanged; no database restore needed\n"),
                Err(error) => log.push_str(&format!("database restore failed: {error:#}\n")),
            }
            let status = match reverted {
                Ok(_) => {
                    let back = ReadyProbe::Exec {
                        command: vec![
                            "wget".into(),
                            "-qO-".into(),
                            format!("http://127.0.0.1:{}/api/health", config.bind.port()),
                        ],
                        expect: Some(format!("\"version\":\"{}\"", args.from_version)),
                    };
                    match driver
                        .wait_ready(&args.container, &back, PANEL_READY_TIMEOUT)
                        .await
                    {
                        Ok(()) => {
                            log.push_str(&format!("panel {} is running again", args.from_version));
                            if restored.is_ok() {
                                "rolled_back"
                            } else {
                                "failed"
                            }
                        }
                        Err(error) => {
                            log.push_str(&format!("the previous panel did not come back: {error}"));
                            "failed"
                        }
                    }
                }
                Err(error) => {
                    log.push_str(&format!(
                        "could not restore the previous container: {error}"
                    ));
                    "failed"
                }
            };
            finish(&pool, id, status, &log).await;
            events::record(
                &pool,
                Event::critical(
                    "update.rolled_back",
                    format!("Panel update to {} rolled back", args.to_version),
                )
                .message(reason),
            )
            .await;
            Ok(false)
        }
    }
}

async fn restore_if_migrated(config: &Config, args: &UpdaterArgs) -> anyhow::Result<Option<()>> {
    let pool = crate::db::connect(config).await?;
    let applied = panel::applied_migration(&pool).await?;
    pool.close().await;
    if applied <= args.migration {
        return Ok(None);
    }
    let key_out = match &config.master_key_file {
        Some(path) => path.clone(),
        None => config.data_dir.join("tmp").join("restore-master.key"),
    };
    panel::restore(panel::RestoreOptions {
        archive: args.backup.clone(),
        passphrase: Some(local_backup_passphrase(config)),
        database_url: config.database_url.clone(),
        master_key_out: key_out.clone(),
        force: true,
        pg_restore: config.pg_restore.clone(),
        known_migration: crate::db::known_migration(),
    })
    .await?;
    if config.master_key_file.is_none() {
        let _ = std::fs::remove_file(key_out);
    }
    Ok(Some(()))
}

/// The signed manifest for the currently running version, when available.
async fn running_release(pool: &PgPool) -> Result<Option<ReleaseManifest>, sqlx::Error> {
    let applied = sqlx::query_scalar!(
        r#"
        SELECT manifest FROM update_history
        WHERE component = 'panel' AND status = 'succeeded' AND to_version = $1 AND manifest IS NOT NULL
        ORDER BY started_at DESC LIMIT 1
        "#,
        dymini_panel_core::VERSION,
    )
    .fetch_optional(pool)
    .await?
    .flatten()
    .and_then(|value| serde_json::from_value::<ReleaseManifest>(value).ok());
    let from_check = last_check(pool)
        .await?
        .and_then(|check| check.manifest)
        .filter(|manifest| manifest.version == dymini_panel_core::VERSION);
    if applied
        .as_ref()
        .is_some_and(|manifest| manifest.images.edge.is_some())
    {
        return Ok(applied);
    }
    if from_check
        .as_ref()
        .is_some_and(|manifest| manifest.images.edge.is_some())
    {
        return Ok(from_check);
    }
    Ok(applied.or(from_check))
}

async fn fetch_release_for_version(
    client: &reqwest::Client,
    config: &Config,
    repo: &str,
    expected: &semver::Version,
) -> Result<Option<GithubRelease>, Error> {
    let tag_url = format!(
        "{}/repos/{repo}/releases/tags/v{expected}",
        config.update_api_url
    );
    if let Ok(bytes) = fetch(client, &tag_url).await {
        if let Ok(release) = serde_json::from_slice::<GithubRelease>(&bytes) {
            if !release.draft && parse_version(&release.tag_name).ok().as_ref() == Some(expected) {
                return Ok(Some(release));
            }
        }
    }
    let list_url = format!(
        "{}/repos/{repo}/releases?per_page=100",
        config.update_api_url
    );
    let releases: Vec<GithubRelease> = serde_json::from_slice(&fetch(client, &list_url).await?)
        .map_err(|error| Error::Node(format!("GitHub releases: {error}")))?;
    Ok(releases.into_iter().find(|release| {
        !release.draft && parse_version(&release.tag_name).ok().as_ref() == Some(expected)
    }))
}

/// Fetch and verify the signed manifest for the running panel version,
/// caching the result in memory and backfilling `update_history.manifest`.
async fn fetch_running_release(state: &AppState) -> Option<ReleaseManifest> {
    {
        let cache = state.updates.running_manifest.read().await;
        if let Some(manifest) = &cache.manifest {
            if manifest.version == dymini_panel_core::VERSION {
                return Some(manifest.clone());
            }
        }
        if cache
            .failed_at
            .is_some_and(|at| at.elapsed() < RUNNING_MANIFEST_RETRY_COOLDOWN)
        {
            return None;
        }
    }
    let key = state.config.update_public_key.as_deref()?;
    let verified = async {
        let settings = crate::db::load_panel_settings(&state.pool)
            .await
            .map_err(|error| Error::Node(format!("{error:#}")))?;
        if !valid_repo(&settings.github_repo) {
            return Err(Error::Validation(format!(
                "update repository '{}' is not owner/name",
                settings.github_repo
            )));
        }
        let expected = parse_version(dymini_panel_core::VERSION)?;
        let client = http_client()?;
        let Some(release) =
            fetch_release_for_version(&client, &state.config, &settings.github_repo, &expected)
                .await?
        else {
            return Ok(None);
        };
        verify_assets(&client, &release, key, &expected)
            .await
            .map(Some)
    }
    .await;
    match verified {
        Ok(Some((manifest, raw))) => {
            {
                let mut cache = state.updates.running_manifest.write().await;
                cache.manifest = Some(manifest.clone());
                cache.failed_at = None;
            }
            let _ = sqlx::query(
                "UPDATE update_history \
                 SET manifest = $2 \
                 WHERE id = ( \
                     SELECT id FROM update_history \
                     WHERE component = 'panel' AND status = 'succeeded' AND to_version = $1 \
                     ORDER BY started_at DESC \
                     LIMIT 1 \
                 )",
            )
            .bind(dymini_panel_core::VERSION)
            .bind(&raw)
            .execute(&state.pool)
            .await;
            Some(manifest)
        }
        Ok(None) => {
            tracing::debug!(
                version = dymini_panel_core::VERSION,
                "running release was not found on GitHub"
            );
            state.updates.running_manifest.write().await.failed_at =
                Some(tokio::time::Instant::now());
            None
        }
        Err(error) => {
            tracing::warn!(
                %error,
                version = dymini_panel_core::VERSION,
                "could not verify the running release manifest"
            );
            state.updates.running_manifest.write().await.failed_at =
                Some(tokio::time::Instant::now());
            None
        }
    }
}

/// Cache image the running panel version ships with, from its verified release.
pub async fn target_cache_image(pool: &PgPool) -> Result<Option<String>, sqlx::Error> {
    Ok(running_release(pool)
        .await?
        .map(|manifest| manifest.images.cache)
        .or_else(|| configured_image("DYMINI_PANEL_CACHE_IMAGE")))
}

pub async fn target_edge_image(state: &AppState) -> Result<Option<String>, sqlx::Error> {
    if let Some(image) = running_release(&state.pool)
        .await?
        .and_then(|manifest| manifest.images.edge)
        .filter(|image| dymini_panel_core::validate_pinned_image(image).is_ok())
    {
        return Ok(Some(image));
    }
    if let Some(image) = fetch_running_release(state)
        .await
        .and_then(|manifest| manifest.images.edge)
        .filter(|image| dymini_panel_core::validate_pinned_image(image).is_ok())
    {
        return Ok(Some(image));
    }
    Ok(configured_image("DYMINI_PANEL_EDGE_IMAGE")
        .filter(|image| dymini_panel_core::validate_pinned_image(image).is_ok()))
}

fn configured_image(variable: &str) -> Option<String> {
    std::env::var(variable)
        .ok()
        .filter(|value| !value.is_empty())
}

/// Agent and cache versions per server.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ComponentStatus {
    pub server_id: Uuid,
    pub server_name: String,
    pub kind: String,
    pub online: bool,
    pub panel_version: Option<String>,
    pub panel_outdated: bool,
    pub is_self: bool,
    pub bootstrap_required: bool,
    pub awaiting_bootstrap: bool,
    pub agent_version: Option<String>,
    pub agent_outdated: bool,
    pub cache_image: Option<String>,
    pub cache_outdated: bool,
}

pub async fn components(state: &AppState) -> Result<Vec<ComponentStatus>, Error> {
    let target_cache = target_cache_image(&state.pool).await.map_err(db_error)?;
    #[derive(sqlx::FromRow)]
    struct Server {
        id: Uuid,
        name: String,
        kind: String,
        agent_version: Option<String>,
        cluster_version: Option<String>,
        live: bool,
        pending: bool,
    }
    let self_id = state.self_server_id().await.map_err(db_error)?;
    let servers = sqlx::query_as::<_, Server>(
        "SELECT id, name, kind, agent_version, cluster_version,
         status='online' AND coalesce(last_heartbeat_at > now() - interval '45 seconds',false) AS live,
         EXISTS (SELECT 1 FROM update_history h WHERE h.server_id = servers.id
            AND h.component = 'panel' AND h.status = 'running' AND h.manifest IS NULL) AS pending
         FROM servers ORDER BY kind, name"
    )
    .fetch_all(&state.pool)
    .await
    .map_err(db_error)?;
    let mut out = Vec::with_capacity(servers.len());
    for server in servers {
        let remote = server.kind == "remote";
        let is_self = self_id == Some(server.id);
        let panel_version = if remote {
            None
        } else if is_self {
            Some(dymini_panel_core::VERSION.to_owned())
        } else {
            server.cluster_version
        };
        let panel_outdated = panel_version
            .as_deref()
            .is_some_and(|v| primary::older(v, dymini_panel_core::VERSION));
        let bootstrap_required = panel_outdated
            && panel_version
                .as_deref()
                .is_some_and(primary::needs_bootstrap);
        let driver: Option<Arc<dyn NodeDriver>> = if remote {
            state.agents.driver(server.id)
        } else if is_self {
            Some(state.local_driver.clone())
        } else {
            None
        };
        let online = if remote {
            driver.is_some()
        } else {
            is_self || server.live
        };
        let cache_image = match &driver {
            Some(driver) => tokio::time::timeout(
                Duration::from_secs(5),
                driver.container_image(CACHE_CONTAINER),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .flatten(),
            None => None,
        };
        let agent_outdated = remote
            && server
                .agent_version
                .as_deref()
                .is_some_and(|version| version != dymini_panel_core::VERSION);
        let cache_outdated = matches!((&cache_image, &target_cache), (Some(current), Some(target)) if current != target);
        out.push(ComponentStatus {
            server_id: server.id,
            server_name: server.name,
            kind: server.kind,
            online,
            is_self,
            panel_version,
            panel_outdated,
            bootstrap_required,
            awaiting_bootstrap: bootstrap_required && server.pending,
            agent_version: if remote { server.agent_version } else { None },
            agent_outdated,
            cache_image,
            cache_outdated,
        });
    }
    Ok(out)
}

/// Update outdated agents first, then caches, one server at a time, in the background.
/// Returns how many components will be updated.
pub async fn update_components(state: &AppState, actor: Option<Uuid>) -> Result<usize, ApplyError> {
    let guard = state.updates.try_start()?;
    let list = components(state).await?;
    let target_cache = target_cache_image(&state.pool).await.map_err(db_error)?;
    let work: Vec<ComponentStatus> = list
        .into_iter()
        .filter(|c| c.online && (c.agent_outdated || c.cache_outdated))
        .collect();
    let count = work
        .iter()
        .map(|c| usize::from(c.agent_outdated) + usize::from(c.cache_outdated))
        .sum();
    if count == 0 {
        return Ok(0);
    }
    let state = state.clone();
    tokio::spawn(async move {
        let _held = guard;
        for component in work {
            let mut agent_ok = true;
            if component.agent_outdated {
                agent_ok = update_agent(&state, &component, actor).await;
            }
            if component.cache_outdated && agent_ok {
                if let Some(target) = &target_cache {
                    update_cache(&state, &component, target, actor).await;
                }
            }
        }
    });
    Ok(count)
}

async fn start_row(
    pool: &PgPool,
    component: &str,
    server_id: Uuid,
    from: Option<&str>,
    to: &str,
    actor: Option<Uuid>,
) -> Option<Uuid> {
    sqlx::query_scalar!(
        r#"
        INSERT INTO update_history (component, server_id, from_version, to_version, status, created_by)
        VALUES ($1, $2, $3, $4, 'running', $5)
        RETURNING id
        "#,
        component,
        server_id,
        from,
        to,
        actor,
    )
    .fetch_one(pool)
    .await
    .ok()
}

async fn update_agent(state: &AppState, component: &ComponentStatus, actor: Option<Uuid>) -> bool {
    let pool = &state.pool;
    let Some(id) = start_row(
        pool,
        "agent",
        component.server_id,
        component.agent_version.as_deref(),
        dymini_panel_core::VERSION,
        actor,
    )
    .await
    else {
        return false;
    };
    match push_agent(state, component, id).await {
        Ok(()) => {
            finish(
                pool,
                id,
                "succeeded",
                &format!(
                    "agent on {} reconnected on {}",
                    component.server_name,
                    dymini_panel_core::VERSION
                ),
            )
            .await;
            true
        }
        Err(error) => {
            finish(pool, id, "failed", &error.to_string()).await;
            events::record(
                pool,
                Event::warning(
                    "update.failed",
                    format!("Agent update on {} failed", component.server_name),
                )
                .server(component.server_id)
                .message(error.to_string()),
            )
            .await;
            false
        }
    }
}

async fn push_agent(state: &AppState, component: &ComponentStatus, id: Uuid) -> Result<(), Error> {
    let session = state
        .agents
        .session(component.server_id)
        .ok_or_else(|| Error::Node("the agent is not connected".into()))?;
    let handle = RemoteHandle(session.clone());
    let info = handle.agent_info().await.map_err(|error| {
        Error::Node(format!("the agent cannot report its target, so it predates self-update; reinstall it with install-agent.sh ({error})"))
    })?;
    if !dymini_panel_core::AGENT_TARGETS.contains(&info.target.as_str()) {
        return Err(Error::Validation(format!(
            "no agent build for {}",
            info.target
        )));
    }
    let path = state
        .config
        .dist_dir
        .join(format!("dymini-panel-agent-{}", info.target));
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| Error::Node(format!("read {}: {error}", path.display())))?;
    let sha256 = dymini_panel_core::sha256_hex(&bytes);
    let published = tokio::fs::read_to_string(path.with_extension("sha256"))
        .await
        .ok()
        .and_then(|text| text.split_whitespace().next().map(str::to_ascii_lowercase));
    if published.as_deref().is_some_and(|hash| hash != sha256) {
        return Err(Error::Validation(format!(
            "{} does not match its .sha256 file",
            path.display()
        )));
    }
    if let Some(manifest) = last_check(&state.pool)
        .await
        .ok()
        .flatten()
        .and_then(|c| c.manifest)
    {
        if manifest.version == dymini_panel_core::VERSION {
            if let Some(expected) = manifest.agents.get(&info.target) {
                if *expected != sha256 {
                    return Err(Error::Validation(
                        "the bundled agent does not match the signed release".into(),
                    ));
                }
            }
        }
    }
    append_log(
        &state.pool,
        id,
        &format!(
            "sending {} ({} bytes, sha256 {sha256}) to {} running {}",
            path.display(),
            bytes.len(),
            component.server_name,
            info.version
        ),
    )
    .await;
    let stream: ByteStream = Box::pin(futures_util::stream::iter(
        bytes
            .chunks(256 * 1024)
            .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>(),
    ));
    handle
        .update_agent(dymini_panel_core::VERSION, &sha256, stream)
        .await?;
    append_log(
        &state.pool,
        id,
        "the agent installed the binary and is restarting",
    )
    .await;
    let deadline = tokio::time::Instant::now() + AGENT_RETURN_TIMEOUT;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let current = state.agents.session(component.server_id);
        let reconnected = current
            .as_ref()
            .is_some_and(|s| s.session_id != session.session_id);
        if reconnected {
            let version = sqlx::query_scalar!(
                r#"SELECT agent_version FROM servers WHERE id = $1"#,
                component.server_id
            )
            .fetch_one(&state.pool)
            .await
            .map_err(db_error)?;
            if version.as_deref() == Some(dymini_panel_core::VERSION) {
                return Ok(());
            }
            return Err(Error::Node(format!(
                "the agent reconnected on {}; it restored its previous binary",
                version.unwrap_or_default()
            )));
        }
        if tokio::time::Instant::now() > deadline {
            return Err(Error::Node(
                "the agent did not reconnect; it restores its previous binary after its grace period".into(),
            ));
        }
    }
}

async fn update_cache(
    state: &AppState,
    component: &ComponentStatus,
    target: &str,
    actor: Option<Uuid>,
) {
    let pool = &state.pool;
    let Some(id) = start_row(
        pool,
        "cache",
        component.server_id,
        component.cache_image.as_deref(),
        target,
        actor,
    )
    .await
    else {
        return;
    };
    let driver: Option<Arc<dyn NodeDriver>> = if component.kind == "remote" {
        state.agents.driver(component.server_id)
    } else {
        Some(state.local_driver.clone())
    };
    let Some(driver) = driver else {
        finish(pool, id, "failed", "the agent is not connected").await;
        return;
    };
    crate::cache::share_files(driver.as_ref()).await;
    append_log(
        pool,
        id,
        &format!("pulling {target} on {}", component.server_name),
    )
    .await;
    if let Err(error) = driver.pull_image(target, None).await {
        finish(pool, id, "failed", &format!("pull failed: {error}")).await;
        return;
    }
    let request = ReplaceContainer {
        name: CACHE_CONTAINER.into(),
        image: target.into(),
        probe: ReadyProbe::Http {
            port: CACHE_ADMIN_PORT,
            path: "/health".into(),
        },
        timeout_secs: 60,
    };
    match driver.replace_container(&request).await {
        Ok(report) => {
            let status = if report.rolled_back {
                "rolled_back"
            } else {
                "succeeded"
            };
            finish(pool, id, status, &report.log).await;
            if report.rolled_back {
                events::record(
                    pool,
                    Event::warning(
                        "update.rolled_back",
                        format!("Cache update on {} rolled back", component.server_name),
                    )
                    .server(component.server_id),
                )
                .await;
            }
        }
        Err(error) => finish(pool, id, "failed", &error.to_string()).await,
    }
}

/// Periodic release check; applies updates when auto-update is on and the
/// maintenance window allows it.
pub fn spawn_background(state: AppState) {
    primary::spawn(state.clone());
    let every = state.config.update_check_secs;
    if every == 0 {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        loop {
            if state.is_cluster_leader() {
                auto_update_tick(&state).await;
            }
            tokio::time::sleep(Duration::from_secs(every)).await;
        }
    });
}

async fn auto_update_tick(state: &AppState) {
    let _ = sqlx::query!(
        r#"
        UPDATE update_history SET status = 'failed', finished_at = now(),
            logs = logs || 'abandoned: no progress for an hour' || chr(10)
        WHERE status = 'running' AND started_at < now() - INTERVAL '1 hour'
        "#
    )
    .execute(&state.pool)
    .await;
    let check = match check(state).await {
        Ok(check) => check,
        Err(error) => {
            tracing::warn!(%error, "release check failed");
            return;
        }
    };
    let Ok(settings) = sqlx::query!(
        r#"SELECT auto_update, maintenance_window FROM panel_settings WHERE id = TRUE"#
    )
    .fetch_one(&state.pool)
    .await
    else {
        return;
    };
    let auto_security =
        match sqlx::query_scalar("SELECT auto_security_update FROM panel_settings WHERE id = TRUE")
            .fetch_one(&state.pool)
            .await
        {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "read the automatic security update setting");
                false
            }
        };
    if !settings.auto_update && !auto_security {
        return;
    }
    let now = Utc::now();
    let minute = u16::try_from(now.hour() * 60 + now.minute()).unwrap_or(0);
    if !in_maintenance_window(settings.maintenance_window.as_deref(), minute).unwrap_or(false) {
        return;
    }
    if let Some(track) = automatic_track(&check, settings.auto_update) {
        match apply_panel(state, None, track).await {
            Ok(id) => tracing::info!(%id, ?track, "automatic panel update started"),
            Err(error) => tracing::warn!(%error, "automatic panel update did not start"),
        }
        return;
    }
    if let Err(error) = update_components(state, None).await {
        tracing::warn!(%error, "automatic component update did not start");
    }
}

/// What an automatic update installs now. Security updates are always included;
/// feature releases only when `features` is on.
fn automatic_track(check: &UpdateCheck, features: bool) -> Option<UpdateTrack> {
    if features && check.verified && check.latest.is_some() {
        return Some(UpdateTrack::Latest);
    }
    check
        .security
        .as_ref()
        .is_some_and(|security| security.verified)
        .then_some(UpdateTrack::Security)
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UpdateHistoryEntry {
    pub id: Uuid,
    pub component: String,
    pub server_id: Option<Uuid>,
    pub server_name: Option<String>,
    pub from_version: Option<String>,
    pub to_version: String,
    pub status: String,
    pub logs: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

pub async fn history(pool: &PgPool, limit: i64) -> Result<Vec<UpdateHistoryEntry>, sqlx::Error> {
    let rows = sqlx::query!(
        r#"
        SELECT h.id, h.component, h.server_id, s.name AS "server_name?", h.from_version,
               h.to_version, h.status, h.logs, h.started_at, h.finished_at
        FROM update_history h
        LEFT JOIN servers s ON s.id = h.server_id
        ORDER BY h.started_at DESC
        LIMIT $1
        "#,
        limit,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| UpdateHistoryEntry {
            id: row.id,
            component: row.component,
            server_id: row.server_id,
            server_name: row.server_name,
            from_version: row.from_version,
            to_version: row.to_version,
            status: row.status,
            logs: row.logs,
            started_at: row.started_at,
            finished_at: row.finished_at,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_updates_install_features_only_when_asked() {
        let info = |version: &str| ReleaseInfo {
            version: version.into(),
            name: None,
            notes: None,
            published_at: None,
            html_url: None,
            kind: feature_kind(),
            security_fixes: false,
        };
        let mut check = UpdateCheck {
            checked_at: Utc::now(),
            current: "0.35.0".into(),
            channel: "stable".into(),
            latest: Some(info("0.36.0")),
            pending: Vec::new(),
            verified: true,
            security: None,
            error: None,
            manifest: None,
            raw_manifest: None,
        };
        assert_eq!(automatic_track(&check, false), None);
        assert_eq!(automatic_track(&check, true), Some(UpdateTrack::Latest));
        check.security = Some(SecurityUpdate {
            release: info("0.35.1"),
            pending: Vec::new(),
            verified: true,
            error: None,
            manifest: None,
            raw_manifest: None,
        });
        assert_eq!(automatic_track(&check, false), Some(UpdateTrack::Security));
        assert_eq!(automatic_track(&check, true), Some(UpdateTrack::Latest));
        // A feature release that does not verify must not hold back the security update.
        check.verified = false;
        assert_eq!(automatic_track(&check, true), Some(UpdateTrack::Security));
        check.security.as_mut().unwrap().verified = false;
        assert_eq!(automatic_track(&check, true), None);
    }

    #[test]
    fn repositories_must_be_owner_and_name() {
        assert!(valid_repo("dymini/panel"));
        assert!(valid_repo("a-b/c.d_e"));
        assert!(!valid_repo("vantanminh"));
        assert!(!valid_repo("a/b/c"));
        assert!(!valid_repo("a/../b"));
        assert!(!valid_repo("a/b?x=1"));
    }

    #[test]
    fn only_three_pre_update_backups_are_kept() {
        let dir = std::env::temp_dir().join(format!("dymini-panel-updates-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for day in 1..=5 {
            std::fs::write(
                dir.join(format!("pre-update-0.1.0-2026010{day}-000000.tar.zst.enc")),
                b"x",
            )
            .unwrap();
        }
        std::fs::write(dir.join("unrelated.txt"), b"x").unwrap();
        prune_backups(&dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left.len(), 4);
        assert!(left[0].contains("20260103"));
        assert_eq!(left[3], "unrelated.txt");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
