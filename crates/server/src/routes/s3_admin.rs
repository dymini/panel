//! S3 destination statistics, bucket usage, and an object browser.
//!
//! Statistics come from the panel's own run history (cheap). Usage and the
//! browser list the bucket itself, bounded in objects and time so a large
//! bucket cannot stall the panel.

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use chrono::{DateTime, NaiveDate, Utc};
use futures_util::StreamExt;
use object_store::ObjectStoreExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::audit;
use crate::auth::AuthUser;
use crate::backup;
use crate::error::ApiError;
use crate::routes::panel_backups::VerifyLock;
use crate::s3;
use crate::state::AppState;

use super::catalog::{bad, conflict, not_found};

/// Objects counted by one usage scan.
const USAGE_LIMIT: usize = 200_000;
const USAGE_TIMEOUT: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
const PAGE_LIMIT: usize = 1_000;

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/s3-destinations/{id}/stats", get(stats))
        .route("/api/v1/s3-destinations/{id}/usage", get(usage))
        .route(
            "/api/v1/s3-destinations/{id}/objects",
            get(objects).delete(delete_object),
        )
        .route(
            "/api/v1/s3-destinations/{id}/verify-backup",
            post(verify_storage_backup),
        )
        .route(
            "/api/v1/s3-destinations/{id}/verifications",
            get(list_verifications),
        )
        .route(
            "/api/v1/s3-destinations/{id}/verifications/{verification_id}",
            get(get_verification),
        )
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct DestinationJob {
    pub id: Uuid,
    pub name: String,
    pub target_kind: String,
    pub enabled: bool,
    pub schedule_cron: Option<String>,
    pub last_status: Option<String>,
    pub last_run_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, ToSchema)]
pub struct DestinationDay {
    pub day: NaiveDate,
    pub runs: i64,
    pub failed: i64,
    pub bytes: i64,
}

#[derive(Serialize, ToSchema)]
pub struct DestinationStats {
    pub destination_id: Uuid,
    pub jobs: Vec<DestinationJob>,
    /// Successful backups whose copies are still kept (not expired by retention).
    pub stored_backups: i64,
    /// Size of those backups as recorded when they were written.
    pub stored_bytes: i64,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
    pub last_failure: Option<String>,
    pub runs_30d: i64,
    pub failed_30d: i64,
    /// Success rate over the last 30 days, 0 to 1; null without runs.
    pub success_ratio_30d: Option<f64>,
    /// Bytes written per day for the last 30 days, oldest first.
    pub daily: Vec<DestinationDay>,
}

#[derive(Serialize, ToSchema)]
pub struct BucketUsage {
    pub prefix: String,
    pub objects: u64,
    pub bytes: u64,
    /// The scan stopped at the object or time limit; real usage is higher.
    pub truncated: bool,
    pub largest: Vec<BucketObject>,
    pub newest_at: Option<DateTime<Utc>>,
    pub oldest_at: Option<DateTime<Utc>>,
    pub scanned_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema, Clone)]
pub struct BucketObject {
    pub key: String,
    pub size_bytes: u64,
    pub last_modified: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct BucketListing {
    pub prefix: String,
    /// "Folders" one level below `prefix`.
    pub prefixes: Vec<String>,
    pub objects: Vec<BucketObject>,
    pub truncated: bool,
}

#[derive(Serialize, ToSchema)]
pub struct DeletedObject {
    pub key: String,
    pub deleted: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct VerifyStorageBackup {
    /// Object key inside the S3 destination bucket to verify.
    pub key: String,
    /// Optional passphrase for encrypted backups. When omitted for a backup
    /// created by this panel, the matching job's saved passphrase is used.
    #[serde(default)]
    pub passphrase: Option<String>,
    /// Optional 64-character hex SHA-256 digest to compare against the object.
    #[serde(default)]
    pub expected_checksum: Option<String>,
}

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub struct StorageBackupVerification {
    pub id: Uuid,
    pub destination_id: Uuid,
    pub object_key: String,
    pub run_id: Option<Uuid>,
    pub status: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub size_bytes: Option<i64>,
    pub sha256: Option<String>,
    pub encrypted: Option<bool>,
    pub compression: Option<String>,
    pub detected_format: Option<String>,
    pub details: Option<Value>,
    pub error: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct VerificationsQuery {
    pub key: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Deserialize)]
pub struct PrefixQuery {
    pub prefix: Option<String>,
}

#[derive(Deserialize)]
pub struct KeyQuery {
    pub key: String,
}

fn object_prefix(prefix: Option<String>) -> Result<Option<object_store::path::Path>, ApiError> {
    match prefix
        .map(|p| p.trim_matches('/').to_owned())
        .filter(|p| !p.is_empty())
    {
        None => Ok(None),
        Some(prefix) if prefix.len() > 1024 || prefix.contains('\0') => Err(bad(
            "invalid_prefix",
            "prefix must be at most 1024 characters",
        )),
        Some(prefix) => s3::object_path(&prefix)
            .map(Some)
            .map_err(|_| bad("invalid_prefix", "prefix is not a valid object path")),
    }
}

async fn ensure_exists(state: &AppState, id: Uuid) -> Result<(), ApiError> {
    let found: Option<Uuid> = sqlx::query_scalar("SELECT id FROM s3_destinations WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?;
    found
        .map(|_| ())
        .ok_or_else(|| not_found("S3 destination not found"))
}

async fn stats(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<DestinationStats>, ApiError> {
    ensure_exists(&state, id).await?;
    let jobs: Vec<DestinationJob> = sqlx::query_as(
        "SELECT j.id, j.name, j.target_kind, j.enabled, j.schedule_cron, \
         (SELECT r.status FROM backup_runs r WHERE r.job_id = j.id AND r.kind = 'backup' ORDER BY r.created_at DESC LIMIT 1) AS last_status, \
         (SELECT r.created_at FROM backup_runs r WHERE r.job_id = j.id AND r.kind = 'backup' ORDER BY r.created_at DESC LIMIT 1) AS last_run_at \
         FROM backup_jobs j WHERE $1 = ANY(j.destination_ids) ORDER BY j.name",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let totals: (i64, i64, Option<DateTime<Utc>>, i64, i64) = sqlx::query_as(
        "SELECT \
           count(*) FILTER (WHERE status IN ('succeeded','partial')), \
           COALESCE(sum(size_bytes) FILTER (WHERE status IN ('succeeded','partial')), 0)::bigint, \
           max(finished_at) FILTER (WHERE status IN ('succeeded','partial')), \
           count(*) FILTER (WHERE created_at > now() - interval '30 days' AND status <> 'expired'), \
           count(*) FILTER (WHERE created_at > now() - interval '30 days' AND status = 'failed') \
         FROM backup_runs WHERE kind = 'backup' AND ($1 = ANY(destination_ids) \
           OR job_id IN (SELECT id FROM backup_jobs WHERE $1 = ANY(destination_ids)))",
    )
    .bind(id)
    .fetch_one(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let last_failure: Option<(DateTime<Utc>, Option<String>)> = sqlx::query_as(
        "SELECT created_at, error FROM backup_runs WHERE kind = 'backup' AND status = 'failed' \
         AND job_id IN (SELECT id FROM backup_jobs WHERE $1 = ANY(destination_ids)) \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let daily: Vec<(NaiveDate, i64, i64, i64)> = sqlx::query_as(
        "SELECT d::date, count(r.id), count(r.id) FILTER (WHERE r.status = 'failed'), \
           COALESCE(sum(r.size_bytes) FILTER (WHERE r.status IN ('succeeded','partial','expired')), 0)::bigint \
         FROM generate_series(current_date - 29, current_date, interval '1 day') d \
         LEFT JOIN backup_runs r ON r.kind = 'backup' AND r.created_at::date = d::date \
           AND r.job_id IN (SELECT id FROM backup_jobs WHERE $1 = ANY(destination_ids)) \
         GROUP BY d ORDER BY d",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let (stored_backups, stored_bytes, last_success_at, runs_30d, failed_30d) = totals;
    Ok(Json(DestinationStats {
        destination_id: id,
        jobs,
        stored_backups,
        stored_bytes,
        last_success_at,
        last_failure_at: last_failure.as_ref().map(|f| f.0),
        last_failure: last_failure.and_then(|f| f.1),
        runs_30d,
        failed_30d,
        success_ratio_30d: (runs_30d > 0)
            .then_some((runs_30d - failed_30d) as f64 / runs_30d as f64),
        daily: daily
            .into_iter()
            .map(|(day, runs, failed, bytes)| DestinationDay {
                day,
                runs,
                failed,
                bytes,
            })
            .collect(),
    }))
}

fn object_view(meta: object_store::ObjectMeta) -> BucketObject {
    BucketObject {
        key: meta.location.to_string(),
        size_bytes: meta.size,
        last_modified: meta.last_modified,
    }
}

fn storage_error(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "storage",
        format!("The bucket answered with an error: {error}"),
    )
}

async fn usage(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<PrefixQuery>,
) -> Result<Json<BucketUsage>, ApiError> {
    let destination = s3::load_destination(&state, id).await?;
    let prefix = object_prefix(query.prefix)?;
    let mut report = BucketUsage {
        prefix: prefix.as_ref().map(ToString::to_string).unwrap_or_default(),
        objects: 0,
        bytes: 0,
        truncated: false,
        largest: Vec::new(),
        newest_at: None,
        oldest_at: None,
        scanned_at: Utc::now(),
    };
    let mut stream = destination.store.list(prefix.as_ref());
    let deadline = tokio::time::Instant::now() + USAGE_TIMEOUT;
    loop {
        let next = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(next) => next,
            Err(_) => {
                report.truncated = true;
                break;
            }
        };
        let Some(item) = next else { break };
        let meta = item.map_err(storage_error)?;
        report.objects += 1;
        report.bytes += meta.size;
        report.newest_at = Some(
            report
                .newest_at
                .map_or(meta.last_modified, |t| t.max(meta.last_modified)),
        );
        report.oldest_at = Some(
            report
                .oldest_at
                .map_or(meta.last_modified, |t| t.min(meta.last_modified)),
        );
        if report.largest.len() < 10
            || report
                .largest
                .last()
                .is_some_and(|o| o.size_bytes < meta.size)
        {
            report.largest.push(object_view(meta));
            report
                .largest
                .sort_by_key(|o| std::cmp::Reverse(o.size_bytes));
            report.largest.truncate(10);
        }
        if report.objects as usize >= USAGE_LIMIT {
            report.truncated = true;
            break;
        }
    }
    Ok(Json(report))
}

async fn objects(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<PrefixQuery>,
) -> Result<Json<BucketListing>, ApiError> {
    let destination = s3::load_destination(&state, id).await?;
    let prefix = object_prefix(query.prefix)?;
    let listed = tokio::time::timeout(
        LIST_TIMEOUT,
        destination.store.list_with_delimiter(prefix.as_ref()),
    )
    .await
    .map_err(|_| storage_error("timed out"))?
    .map_err(storage_error)?;
    let mut objects: Vec<BucketObject> = listed.objects.into_iter().map(object_view).collect();
    objects.sort_by_key(|o| std::cmp::Reverse(o.last_modified));
    let truncated = objects.len() > PAGE_LIMIT;
    objects.truncate(PAGE_LIMIT);
    let mut prefixes: Vec<String> = listed
        .common_prefixes
        .into_iter()
        .map(|p| p.to_string())
        .collect();
    prefixes.sort();
    Ok(Json(BucketListing {
        prefix: prefix.map(|p| p.to_string()).unwrap_or_default(),
        prefixes,
        objects,
        truncated,
    }))
}

async fn delete_object(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<KeyQuery>,
) -> Result<Json<DeletedObject>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let destination = s3::load_destination(&state, id).await?;
    let key = query.key.trim_matches('/').to_owned();
    if key.is_empty() || key.len() > 1024 {
        return Err(bad("invalid_key", "key must be 1 to 1024 characters"));
    }
    let path =
        s3::object_path(&key).map_err(|_| bad("invalid_key", "key is not a valid object path"))?;
    tokio::time::timeout(LIST_TIMEOUT, destination.store.delete(&path))
        .await
        .map_err(|_| storage_error("timed out"))?
        .map_err(storage_error)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "s3.object_delete",
        "s3_destination",
        Some(&id.to_string()),
        json!({ "key": key, "via_mcp": auth.via_mcp }),
        None,
    )
    .await;
    Ok(Json(DeletedObject { key, deleted: true }))
}

fn validate_checksum_hex(value: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad(
            "invalid_checksum",
            "expected_checksum must be a 64-character hexadecimal SHA-256 digest",
        ));
    }
    Ok(Some(raw.to_ascii_lowercase()))
}

pub(crate) struct StorageVerifyParams {
    pub destination_id: Uuid,
    pub key: String,
    pub run_id: Option<Uuid>,
    pub sync_panel_run: bool,
    pub passphrase: Option<String>,
    pub expected_checksum: Option<String>,
    pub actor_id: Uuid,
    pub via_mcp: bool,
}

pub(crate) async fn start_storage_verification(
    state: &AppState,
    params: StorageVerifyParams,
) -> Result<(StatusCode, Json<StorageBackupVerification>), ApiError> {
    let key = params.key.trim_matches('/').to_owned();
    if key.is_empty() || key.len() > 1024 {
        return Err(bad("invalid_key", "key must be 1 to 1024 characters"));
    }
    let path =
        s3::object_path(&key).map_err(|_| bad("invalid_key", "key is not a valid object path"))?;
    let expected_checksum = validate_checksum_hex(params.expected_checksum.as_deref())?;
    let destination = s3::load_destination(state, params.destination_id).await?;
    // Verify the object exists in storage before queueing background work.
    match tokio::time::timeout(LIST_TIMEOUT, destination.store.head(&path)).await {
        Ok(Ok(_)) => {}
        Ok(Err(object_store::Error::NotFound { .. })) => {
            return Err(not_found("backup object not found in S3 destination"));
        }
        Ok(Err(error)) => return Err(storage_error(s3::clean_error(&error.to_string()))),
        Err(_) => return Err(storage_error("timed out checking object in storage")),
    }
    let Some(lock) = VerifyLock::try_acquire(&state.pool).await? else {
        return Err(conflict(
            "verification_busy",
            "a backup verification is already running",
        ));
    };
    let row: StorageBackupVerification = sqlx::query_as(
        "INSERT INTO storage_backup_verifications(destination_id, object_key, run_id, status) \
         VALUES($1, $2, $3, 'running') \
         RETURNING id, destination_id, object_key, run_id, status, started_at, finished_at, \
                   size_bytes, sha256, encrypted, compression, detected_format, details, error",
    )
    .bind(params.destination_id)
    .bind(&key)
    .bind(params.run_id)
    .fetch_one(&state.pool)
    .await
    .map_err(ApiError::database)?;
    if params.sync_panel_run {
        if let Some(run_id) = params.run_id {
            let _ = sqlx::query(
                "INSERT INTO panel_backup_verifications(run_id, destination_id, status) \
                 VALUES($1, $2, 'running') \
                 ON CONFLICT(run_id, destination_id) DO UPDATE \
                 SET status='running', started_at=now(), finished_at=NULL, manifest=NULL, error=NULL",
            )
            .bind(run_id)
            .bind(params.destination_id)
            .execute(&state.pool)
            .await;
        }
    }
    audit::record(
        &state.pool,
        Some(params.actor_id),
        "s3.backup_verify",
        "s3_destination",
        Some(&params.destination_id.to_string()),
        json!({
            "verification_id": row.id,
            "key": key,
            "run_id": params.run_id,
            "via_mcp": params.via_mcp,
        }),
        None,
    )
    .await;

    let state = state.clone();
    let verification_id = row.id;
    let destination_id = params.destination_id;
    let run_id = params.run_id;
    let sync_panel_run = params.sync_panel_run;
    let passphrase = params.passphrase;
    tokio::spawn(async move {
        let result = tokio::time::timeout(Duration::from_secs(600), async {
            let stream = s3::download(destination.store, &key).await.map_err(|_| {
                anyhow::anyhow!("download stream error: object could not be downloaded")
            })?;
            crate::panel::verify_storage_object(
                stream,
                &key,
                passphrase.as_deref(),
                expected_checksum.as_deref(),
                &state.config,
            )
            .await
        })
        .await;
        match result {
            Ok(Ok(report)) => {
                let size_i64 = i64::try_from(report.size_bytes).ok();
                let _ = sqlx::query(
                    "UPDATE storage_backup_verifications \
                     SET status='succeeded', finished_at=now(), size_bytes=$2, sha256=$3, \
                         encrypted=$4, compression=$5, detected_format=$6, details=$7, error=NULL \
                     WHERE id=$1",
                )
                .bind(verification_id)
                .bind(size_i64)
                .bind(&report.sha256)
                .bind(report.encrypted)
                .bind(&report.compression)
                .bind(&report.detected_format)
                .bind(&report.details)
                .execute(&state.pool)
                .await;
                if sync_panel_run {
                    if let Some(run_id) = run_id {
                        let _ = sqlx::query(
                            "UPDATE panel_backup_verifications \
                             SET status='succeeded', finished_at=now(), manifest=$3, error=NULL \
                             WHERE run_id=$1 AND destination_id=$2",
                        )
                        .bind(run_id)
                        .bind(destination_id)
                        .bind(&report.details)
                        .execute(&state.pool)
                        .await;
                    }
                }
            }
            Ok(Err(err)) => {
                let message = crate::panel::classify_verify_error(&err);
                let _ = sqlx::query(
                    "UPDATE storage_backup_verifications \
                     SET status='failed', finished_at=now(), error=$2 WHERE id=$1",
                )
                .bind(verification_id)
                .bind(&message)
                .execute(&state.pool)
                .await;
                if sync_panel_run {
                    if let Some(run_id) = run_id {
                        let _ = sqlx::query(
                            "UPDATE panel_backup_verifications \
                             SET status='failed', finished_at=now(), manifest=NULL, error=$3 \
                             WHERE run_id=$1 AND destination_id=$2",
                        )
                        .bind(run_id)
                        .bind(destination_id)
                        .bind(&message)
                        .execute(&state.pool)
                        .await;
                    }
                }
                crate::events::record(
                    &state.pool,
                    crate::events::Event::warning(
                        "backup.storage_verify_failed",
                        "Storage backup verification failed",
                    )
                    .message(message)
                    .payload(json!({
                        "verification_id": verification_id,
                        "destination_id": destination_id,
                        "key": key,
                        "run_id": run_id,
                    })),
                )
                .await;
            }
            Err(_) => {
                let message = "Verification timed out after ten minutes.".to_owned();
                let _ = sqlx::query(
                    "UPDATE storage_backup_verifications \
                     SET status='failed', finished_at=now(), error=$2 WHERE id=$1",
                )
                .bind(verification_id)
                .bind(&message)
                .execute(&state.pool)
                .await;
                if sync_panel_run {
                    if let Some(run_id) = run_id {
                        let _ = sqlx::query(
                            "UPDATE panel_backup_verifications \
                             SET status='failed', finished_at=now(), manifest=NULL, error=$3 \
                             WHERE run_id=$1 AND destination_id=$2",
                        )
                        .bind(run_id)
                        .bind(destination_id)
                        .bind(&message)
                        .execute(&state.pool)
                        .await;
                    }
                }
            }
        }
        lock.release().await;
    });

    Ok((StatusCode::ACCEPTED, Json(row)))
}

async fn verify_storage_backup(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<VerifyStorageBackup>,
) -> Result<(StatusCode, Json<StorageBackupVerification>), ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let key = body.key.trim_matches('/').to_owned();
    if key.is_empty() || key.len() > 1024 {
        return Err(bad("invalid_key", "key must be 1 to 1024 characters"));
    }
    // If this object belongs to a backup run created by this panel, automatically
    // link its run_id and fall back to its saved passphrase and checksum when omitted.
    let matched: Option<(Uuid, Uuid, Option<String>, Value)> = sqlx::query_as(
        "SELECT id, job_id, checksum, meta FROM backup_runs \
         WHERE kind = 'backup' AND status IN ('succeeded', 'partial') \
           AND $1 = ANY(object_keys) AND $2 = ANY(destination_ids) \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&key)
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;

    let mut run_id = None;
    let mut sync_panel_run = false;
    let mut passphrase = body.passphrase.filter(|p| !p.is_empty());
    let mut expected_checksum = body.expected_checksum.filter(|c| !c.trim().is_empty());

    if let Some((matched_run, job_id, run_checksum, meta)) = matched {
        run_id = Some(matched_run);
        sync_panel_run = matches!(
            meta["target_kind"].as_str(),
            Some("panel_db" | "panel_settings")
        );
        if expected_checksum.is_none() {
            expected_checksum = run_checksum.filter(|c| c.len() == 64);
        }
        if passphrase.is_none() {
            if let Ok(job) = backup::load_job(&state, job_id).await {
                passphrase = job.passphrase;
            }
        }
    }

    start_storage_verification(
        &state,
        StorageVerifyParams {
            destination_id: id,
            key,
            run_id,
            sync_panel_run,
            passphrase,
            expected_checksum,
            actor_id: auth.id,
            via_mcp: auth.via_mcp,
        },
    )
    .await
}

async fn mark_stale_storage_verifications(
    state: &AppState,
    rows: &mut [StorageBackupVerification],
) {
    let now = Utc::now();
    for item in rows.iter_mut() {
        if item.status == "running" && now - item.started_at > chrono::Duration::minutes(15) {
            item.status = "failed".into();
            item.finished_at = Some(now);
            item.error = Some("Verification was interrupted; run it again.".into());
            let _ = sqlx::query(
                "UPDATE storage_backup_verifications \
                 SET status='failed', finished_at=now(), error='Verification was interrupted; run it again.' \
                 WHERE id=$1 AND status='running'",
            )
            .bind(item.id)
            .execute(&state.pool)
            .await;
        }
    }
}

async fn list_verifications(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<VerificationsQuery>,
) -> Result<Json<Vec<StorageBackupVerification>>, ApiError> {
    auth.require_admin()?;
    ensure_exists(&state, id).await?;
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let key_filter = query
        .key
        .map(|k| k.trim_matches('/').to_owned())
        .filter(|k| !k.is_empty());
    let mut rows: Vec<StorageBackupVerification> = sqlx::query_as(
        "SELECT id, destination_id, object_key, run_id, status, started_at, finished_at, \
                size_bytes, sha256, encrypted, compression, detected_format, details, error \
         FROM storage_backup_verifications \
         WHERE destination_id = $1 AND ($2::text IS NULL OR object_key = $2) \
         ORDER BY started_at DESC LIMIT $3",
    )
    .bind(id)
    .bind(key_filter)
    .bind(limit)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    mark_stale_storage_verifications(&state, &mut rows).await;
    Ok(Json(rows))
}

async fn get_verification(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((id, verification_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<StorageBackupVerification>, ApiError> {
    auth.require_admin()?;
    let mut row: StorageBackupVerification = sqlx::query_as(
        "SELECT id, destination_id, object_key, run_id, status, started_at, finished_at, \
                size_bytes, sha256, encrypted, compression, detected_format, details, error \
         FROM storage_backup_verifications \
         WHERE destination_id = $1 AND id = $2",
    )
    .bind(id)
    .bind(verification_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| not_found("backup verification not found"))?;
    mark_stale_storage_verifications(&state, std::slice::from_mut(&mut row)).await;
    Ok(Json(row))
}

pub(crate) async fn list_verifications_for_run(
    state: &AppState,
    run_id: Uuid,
    limit: i64,
) -> Result<Vec<StorageBackupVerification>, ApiError> {
    let mut rows: Vec<StorageBackupVerification> = sqlx::query_as(
        "SELECT id, destination_id, object_key, run_id, status, started_at, finished_at, \
                size_bytes, sha256, encrypted, compression, detected_format, details, error \
         FROM storage_backup_verifications \
         WHERE run_id = $1 \
         ORDER BY started_at DESC LIMIT $2",
    )
    .bind(run_id)
    .bind(limit.clamp(1, 100))
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    mark_stale_storage_verifications(state, &mut rows).await;
    Ok(rows)
}
