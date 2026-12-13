//! Host health: operating system support, pending (security) updates, disks,
//! and outdated panel components, scanned automatically and on demand.
//!
//! Each scan starts a short-lived container from [`HOST_PROBE_IMAGE`] with the
//! host's root filesystem mounted read-only and no network, so it works the
//! same on local and remote servers and cannot change the host.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Json;
use chrono::{DateTime, Utc};
use dymini_panel_core::hostscan::{
    parse_disk_usage, parse_host_scan, DirUsage, HostFinding, HostReport, DISK_USAGE_SCRIPT,
    HOST_PROBE_IMAGE, HOST_SCAN_SCRIPT,
};
use dymini_panel_core::{validate_host_path, ContainerSpec, NodeDriver, VolumeMount};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::audit;
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::nodes::driver_for;
use crate::state::AppState;

use super::catalog::{bad, not_found};

/// Automatic scans run when the last one is older than this.
const SCAN_EVERY: chrono::Duration = chrono::Duration::hours(12);
const SCAN_TIMEOUT: Duration = Duration::from_secs(120);
const USAGE_TIMEOUT: Duration = Duration::from_secs(150);

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/system/health", get(system_health))
        .route("/api/v1/servers/{id}/health", get(server_health))
        .route("/api/v1/servers/{id}/health/scan", post(scan_now))
        .route("/api/v1/servers/{id}/disk-usage", get(disk_usage))
}

#[derive(Serialize, ToSchema)]
pub struct HostHealthView {
    pub server_id: Uuid,
    pub scanned_at: Option<DateTime<Utc>>,
    pub duration_ms: i64,
    /// Why the last scan failed, if it did.
    pub error: Option<String>,
    pub report: Option<HostReport>,
}

#[derive(Serialize, ToSchema)]
pub struct ServerHealthSummary {
    pub server_id: Uuid,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub scanned_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub os: Option<String>,
    pub support_status: Option<String>,
    pub security_updates: usize,
    pub updates: usize,
    pub reboot_required: bool,
    /// Fullest filesystem, in percent.
    pub disk_max_percent: Option<f64>,
    pub critical: usize,
    pub warning: usize,
}

#[derive(Serialize, ToSchema)]
pub struct SystemHealth {
    pub panel_version: String,
    /// Newer panel release, from the last update check.
    pub latest_version: Option<String>,
    pub servers: Vec<ServerHealthSummary>,
    /// Every finding across servers and components, critical first.
    pub findings: Vec<ServerFinding>,
    pub checked_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct ServerFinding {
    pub server_id: Option<Uuid>,
    pub server_name: Option<String>,
    #[serde(flatten)]
    pub finding: HostFinding,
}

#[derive(Serialize, ToSchema)]
pub struct DiskUsageView {
    pub server_id: Uuid,
    pub path: String,
    /// Largest folders directly below `path` (the first entry is `path` itself).
    pub entries: Vec<DirUsage>,
    pub elapsed_ms: u64,
}

#[derive(Deserialize)]
pub struct UsageQuery {
    pub path: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ScanRow {
    scanned_at: DateTime<Utc>,
    duration_ms: i64,
    error: Option<String>,
    report: Option<serde_json::Value>,
}

/// Probes older than this are left over (the longest probe runs 150 seconds).
const PROBE_STALE: chrono::Duration = chrono::Duration::minutes(15);

/// Run a POSIX script in a throwaway container that sees the host at `/host`.
/// The container's name is recorded first so [`sweep_probes`] can remove it if
/// the panel stops before this function does.
async fn run_probe(
    state: &AppState,
    server_id: Uuid,
    driver: &dyn NodeDriver,
    script: &str,
    args: &[String],
    timeout: Duration,
) -> Result<String, String> {
    driver
        .pull_image(HOST_PROBE_IMAGE, None)
        .await
        .map_err(|error| format!("could not pull the probe image: {error}"))?;
    let name = format!(
        "dymini-panel-probe-{}",
        hex::encode(dymini_panel_core::random_bytes::<5>())
    );
    let mut command = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
        "probe".to_owned(),
    ];
    command.extend(args.iter().cloned());
    let spec = ContainerSpec {
        name: name.clone(),
        image: HOST_PROBE_IMAGE.into(),
        env: Vec::new(),
        command,
        ports: Vec::new(),
        volumes: vec![VolumeMount {
            source: "/".into(),
            target: "/host".into(),
            read_only: true,
        }],
        memory_bytes: Some(256 * 1024 * 1024),
        nano_cpus: Some(500_000_000),
        restart: "no".into(),
        network: Some("none".into()),
        labels: vec![("dymini-panel.probe".into(), "host".into())],
    };
    sqlx::query("INSERT INTO host_probes (name, server_id) VALUES ($1, $2)")
        .bind(&name)
        .bind(server_id)
        .execute(&state.pool)
        .await
        .map_err(|error| format!("could not record the probe: {error}"))?;
    let id = match driver.create_container(&spec).await {
        Ok(id) => id,
        Err(error) => {
            forget_probe(state, &name).await;
            return Err(format!("could not create the probe: {error}"));
        }
    };
    let result = async {
        driver
            .start_container(&id)
            .await
            .map_err(|error| format!("could not start the probe: {error}"))?;
        let deadline = Instant::now() + timeout;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !driver.container_running(&id).await.unwrap_or(false) {
                break;
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "the probe did not finish within {} seconds",
                    timeout.as_secs()
                ));
            }
        }
        driver
            .container_logs(&id, 50_000)
            .await
            .map_err(|error| format!("could not read the probe output: {error}"))
    }
    .await;
    if driver.remove_container(&id, true).await.is_ok() {
        forget_probe(state, &name).await;
    }
    result
}

async fn forget_probe(state: &AppState, name: &str) {
    if let Err(error) = sqlx::query("DELETE FROM host_probes WHERE name = $1")
        .bind(name)
        .execute(&state.pool)
        .await
    {
        tracing::debug!(%error, name, "probe row was not removed");
    }
}

/// Remove probe containers left behind by an earlier run of the panel. With
/// `all`, every recorded probe is stale (used at startup, before any probe runs).
pub async fn sweep_probes(state: &AppState, all: bool) {
    let cutoff = if all {
        Utc::now() + chrono::Duration::seconds(1)
    } else {
        Utc::now() - PROBE_STALE
    };
    let rows: Vec<(String, Uuid)> =
        match sqlx::query_as("SELECT name, server_id FROM host_probes WHERE created_at < $1")
            .bind(cutoff)
            .fetch_all(&state.pool)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::debug!(%error, "probe sweep query failed");
                return;
            }
        };
    for (name, server_id) in rows {
        // An offline agent keeps its rows; they are retried on the next sweep.
        let Ok(driver) = driver_for(state, server_id).await else {
            continue;
        };
        match driver.remove_container(&name, true).await {
            Ok(()) => forget_probe(state, &name).await,
            Err(error) if is_missing(&error.to_string()) => forget_probe(state, &name).await,
            Err(error) => tracing::debug!(%error, name, "leftover probe was not removed"),
        }
    }
}

fn is_missing(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("no such container")
        || message.contains("not found")
        || message.contains("404")
}

/// Scan one server and store the result. Errors are stored too.
pub async fn scan_server(state: &AppState, server_id: Uuid) -> Result<HostHealthView, ApiError> {
    let started = Instant::now();
    let outcome: Result<HostReport, String> = match driver_for(state, server_id).await {
        Ok(driver) => run_probe(
            state,
            server_id,
            driver.as_ref(),
            HOST_SCAN_SCRIPT,
            &[],
            SCAN_TIMEOUT,
        )
        .await
        .and_then(|output| {
            if output.contains("@@end") {
                Ok(parse_host_scan(&output, Utc::now().date_naive()))
            } else {
                Err("the probe stopped before finishing".into())
            }
        }),
        Err(error) => Err(error.public_message()),
    };
    let duration_ms = started.elapsed().as_millis() as i64;
    let (report, error) = match outcome {
        Ok(report) => (Some(report), None),
        Err(error) => (None, Some(error)),
    };
    let report_json = report
        .as_ref()
        .map(|r| serde_json::to_value(r).unwrap_or_default());
    sqlx::query(
        "INSERT INTO host_scans (server_id, scanned_at, duration_ms, error, report) VALUES ($1, now(), $2, $3, $4) \
         ON CONFLICT (server_id) DO UPDATE SET scanned_at = now(), duration_ms = EXCLUDED.duration_ms, \
         error = EXCLUDED.error, report = COALESCE(EXCLUDED.report, host_scans.report)",
    )
    .bind(server_id)
    .bind(duration_ms)
    .bind(&error)
    .bind(&report_json)
    .execute(&state.pool)
    .await
    .map_err(ApiError::database)?;
    if let Some(report) = &report {
        let critical = report
            .findings
            .iter()
            .filter(|f| f.severity == "critical")
            .count();
        if critical > 0 {
            crate::events::record(
                &state.pool,
                crate::events::Event::warning(
                    "host.health",
                    format!(
                        "{critical} critical host finding(s): {}",
                        report.findings[0].title
                    ),
                )
                .server(server_id),
            )
            .await;
        }
    }
    load(state, server_id).await
}

async fn load(state: &AppState, server_id: Uuid) -> Result<HostHealthView, ApiError> {
    let row: Option<ScanRow> = sqlx::query_as(
        "SELECT scanned_at, duration_ms, error, report FROM host_scans WHERE server_id = $1",
    )
    .bind(server_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    Ok(match row {
        Some(row) => HostHealthView {
            server_id,
            scanned_at: Some(row.scanned_at),
            duration_ms: row.duration_ms,
            error: row.error,
            report: row
                .report
                .and_then(|value| serde_json::from_value(value).ok()),
        },
        None => HostHealthView {
            server_id,
            scanned_at: None,
            duration_ms: 0,
            error: None,
            report: None,
        },
    })
}

async fn ensure_server(state: &AppState, id: Uuid) -> Result<(), ApiError> {
    let found: Option<Uuid> = sqlx::query_scalar("SELECT id FROM servers WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?;
    found
        .map(|_| ())
        .ok_or_else(|| not_found("server not found"))
}

async fn server_health(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<HostHealthView>, ApiError> {
    ensure_server(&state, id).await?;
    Ok(Json(load(&state, id).await?))
}

async fn scan_now(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<HostHealthView>, ApiError> {
    auth.require_write()?;
    ensure_server(&state, id).await?;
    let view = scan_server(&state, id).await?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "host.scan",
        "server",
        Some(&id.to_string()),
        json!({ "ok": view.error.is_none() }),
        None,
    )
    .await;
    Ok(Json(view))
}

async fn disk_usage(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<UsageQuery>,
) -> Result<Json<DiskUsageView>, ApiError> {
    ensure_server(&state, id).await?;
    let path = query.path.unwrap_or_else(|| "/".into());
    let path = if path.len() > 1 {
        path.trim_end_matches('/').to_owned()
    } else {
        path
    };
    if path != "/" {
        validate_host_path(&path).map_err(|e| bad("invalid_path", e.to_string()))?;
    }
    let driver: Arc<dyn NodeDriver> = driver_for(&state, id).await?;
    let started = Instant::now();
    let arg = if path == "/" {
        String::new()
    } else {
        path.clone()
    };
    let output = run_probe(
        &state,
        id,
        driver.as_ref(),
        DISK_USAGE_SCRIPT,
        &[arg],
        USAGE_TIMEOUT,
    )
    .await
    .map_err(|message| ApiError::new(StatusCode::BAD_GATEWAY, "probe_failed", message))?;
    Ok(Json(DiskUsageView {
        server_id: id,
        path,
        entries: parse_disk_usage(&output),
        elapsed_ms: started.elapsed().as_millis() as u64,
    }))
}

async fn system_health(
    State(state): State<AppState>,
    _auth: AuthUser,
) -> Result<Json<SystemHealth>, ApiError> {
    let servers: Vec<(Uuid, String, String, String)> =
        sqlx::query_as("SELECT id, name, kind, status FROM servers ORDER BY kind, name")
            .fetch_all(&state.pool)
            .await
            .map_err(ApiError::database)?;
    let mut summaries = Vec::new();
    let mut findings = Vec::new();
    for (id, name, kind, status) in servers {
        let view = load(&state, id).await?;
        let report = view.report.as_ref();
        if let Some(report) = report {
            findings.extend(
                report
                    .findings
                    .iter()
                    .cloned()
                    .map(|finding| ServerFinding {
                        server_id: Some(id),
                        server_name: Some(name.clone()),
                        finding,
                    }),
            );
        }
        summaries.push(ServerHealthSummary {
            server_id: id,
            kind,
            status,
            scanned_at: view.scanned_at,
            error: view.error.clone(),
            os: report.map(|r| {
                if r.os.pretty_name.is_empty() {
                    r.os.name.clone()
                } else {
                    r.os.pretty_name.clone()
                }
            }),
            support_status: report.map(|r| r.os.support_status.clone()),
            security_updates: report.map_or(0, |r| r.packages.security),
            updates: report.map_or(0, |r| r.packages.upgradable),
            reboot_required: report.is_some_and(|r| r.packages.reboot_required),
            disk_max_percent: report.and_then(|r| {
                r.filesystems
                    .iter()
                    .map(|f| f.used_percent)
                    .reduce(f64::max)
            }),
            critical: report.map_or(0, |r| {
                r.findings
                    .iter()
                    .filter(|f| f.severity == "critical")
                    .count()
            }),
            warning: report.map_or(0, |r| {
                r.findings
                    .iter()
                    .filter(|f| f.severity == "warning")
                    .count()
            }),
            name,
        });
    }
    let latest_version = crate::update::last_check(&state.pool)
        .await
        .ok()
        .flatten()
        .and_then(|check| check.latest.map(|release| release.version));
    if let Some(version) = &latest_version {
        findings.push(ServerFinding {
            server_id: None,
            server_name: None,
            finding: HostFinding {
                severity: "warning".into(),
                category: "components".into(),
                check: "panel_outdated".into(),
                title: format!("Dymini Panel {version} is available"),
                detail: format!(
                    "This panel runs {}. Install the update from System → Updates.",
                    dymini_panel_core::VERSION
                ),
            },
        });
    }
    if let Ok(components) = crate::update::components(&state).await {
        for component in components {
            let outdated: Vec<&str> = [
                ("agent", component.agent_outdated),
                ("cache", component.cache_outdated),
            ]
            .into_iter()
            .filter_map(|(name, outdated)| outdated.then_some(name))
            .collect();
            if !outdated.is_empty() {
                findings.push(ServerFinding {
                    server_id: Some(component.server_id),
                    server_name: Some(component.server_name.clone()),
                    finding: HostFinding {
                        severity: "warning".into(),
                        category: "components".into(),
                        check: "component_outdated".into(),
                        title: format!(
                            "Outdated {} on {}",
                            outdated.join(" and "),
                            component.server_name
                        ),
                        detail: "Update it from System → Updates → Components.".into(),
                    },
                });
            }
        }
    }
    let rank = |s: &str| match s {
        "critical" => 0,
        "warning" => 1,
        _ => 2,
    };
    findings.sort_by_key(|f| rank(&f.finding.severity));
    Ok(Json(SystemHealth {
        panel_version: dymini_panel_core::VERSION.into(),
        latest_version,
        servers: summaries,
        findings,
        checked_at: Utc::now(),
    }))
}

/// Scan servers whose last scan is older than 12 hours, one at a time.
pub async fn run(state: AppState) {
    // Remote agents reconnect shortly after a restart: the first sweep handles
    // the local server and agents already back, later sweeps the rest.
    tokio::time::sleep(Duration::from_secs(20)).await;
    sweep_probes(&state, true).await;
    tokio::time::sleep(Duration::from_secs(100)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(15 * 60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        sweep_probes(&state, false).await;
        let due: Result<Vec<Uuid>, sqlx::Error> = sqlx::query_scalar(
            "SELECT s.id FROM servers s LEFT JOIN host_scans h ON h.server_id = s.id \
             WHERE (s.kind IN ('local', 'primary') OR s.status = 'online') AND (h.scanned_at IS NULL OR h.scanned_at < $1) \
             ORDER BY h.scanned_at NULLS FIRST LIMIT 5",
        )
        .bind(Utc::now() - SCAN_EVERY)
        .fetch_all(&state.pool)
        .await;
        for id in due.unwrap_or_default() {
            if let Err(error) = scan_server(&state, id).await {
                tracing::debug!(message = %error.public_message(), %id, "host scan failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_containers_are_recognised() {
        assert!(super::is_missing(
            "Docker responded with status code 404: No such container: dymini-panel-probe-ab"
        ));
        assert!(!super::is_missing("permission denied"));
    }
}
