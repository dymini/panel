//! Self-update endpoints under `/api/v1/system/updates`. Admin only.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::audit;
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::state::AppState;
use crate::update::{
    self, ApplyError, ComponentStatus, UpdateCheck, UpdateHistoryEntry, UpdateTrack,
};

use super::catalog::{bad, conflict, core_error};

#[derive(Serialize, ToSchema)]
pub struct UpdateOverview {
    pub current_version: String,
    /// `stable` or `prerelease`.
    pub channel: String,
    /// Every verified release installs automatically, new features included.
    pub auto_update: bool,
    /// Verified security updates (patch releases of the installed version) install
    /// automatically. Always the case while `auto_update` is on.
    pub auto_security_update: bool,
    /// `HH:MM-HH:MM` in UTC; automatic updates wait for it. Empty means any time.
    pub maintenance_window: Option<String>,
    pub repository: String,
    /// A release signing key is configured, so verified releases can be applied.
    pub signing_key: bool,
    /// Why "Update now" is unavailable, if it is.
    pub apply_blocker: Option<String>,
    /// Cache image for this panel version, from its signed release.
    pub target_cache_image: Option<String>,
    pub last_check: Option<UpdateCheck>,
    pub components: Vec<ComponentStatus>,
    pub history: Vec<UpdateHistoryEntry>,
}

#[derive(Deserialize, ToSchema)]
pub struct UpdateSettings {
    /// `stable` or `prerelease`.
    pub channel: String,
    /// Install every verified release automatically, new features included.
    pub auto_update: bool,
    /// Install verified security updates automatically. Omit to keep the saved value.
    #[serde(default)]
    pub auto_security_update: Option<bool>,
    pub maintenance_window: Option<String>,
}

#[derive(Default, Deserialize, ToSchema)]
pub struct ApplyUpdate {
    /// `latest` (default) installs the newest release; `security` installs the newest
    /// patch release of the installed version, without new features.
    #[serde(default)]
    pub track: UpdateTrack,
}

#[derive(Serialize, ToSchema)]
pub struct UpdateStarted {
    pub history_id: Uuid,
}

#[derive(Serialize, ToSchema)]
pub struct ComponentsStarted {
    /// Agents and caches queued for an update.
    pub queued: usize,
}

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/system/updates", get(overview))
        .route("/api/v1/system/updates/check", post(check))
        .route("/api/v1/system/updates/settings", put(settings))
        .route("/api/v1/system/updates/apply", post(apply))
        .route(
            "/api/v1/system/updates/primaries/{id}",
            post(update_primary),
        )
        .route("/api/v1/system/updates/components", post(components))
}

fn apply_error(error: ApplyError) -> ApiError {
    match error {
        ApplyError::Conflict(message) => conflict("update_unavailable", message),
        ApplyError::Failed(error) => core_error(error),
    }
}

async fn overview(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<UpdateOverview>, ApiError> {
    auth.require_admin()?;
    let settings = sqlx::query!(
        r#"
        SELECT github_repo, update_channel, auto_update, maintenance_window
        FROM panel_settings WHERE id = TRUE
        "#
    )
    .fetch_one(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let auto_security_update =
        sqlx::query_scalar("SELECT auto_security_update FROM panel_settings WHERE id = TRUE")
            .fetch_one(&state.pool)
            .await
            .map_err(ApiError::database)?;
    let last_check = update::last_public_check(&state.pool)
        .await
        .map_err(ApiError::database)?;
    let components = update::components(&state).await.map_err(core_error)?;
    let history = update::history(&state.pool, 30)
        .await
        .map_err(ApiError::database)?;
    Ok(Json(UpdateOverview {
        current_version: dymini_panel_core::VERSION.into(),
        channel: settings.update_channel,
        auto_update: settings.auto_update,
        auto_security_update,
        maintenance_window: settings.maintenance_window,
        repository: settings.github_repo,
        signing_key: state.config.update_public_key.is_some(),
        apply_blocker: update::apply_blocker(&state).await,
        target_cache_image: update::target_cache_image(&state.pool)
            .await
            .map_err(ApiError::database)?,
        last_check,
        components,
        history,
    }))
}

async fn check(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<UpdateCheck>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let check = update::check(&state).await.map_err(core_error)?;
    Ok(Json(check.public()))
}

async fn settings(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(body): Json<UpdateSettings>,
) -> Result<Json<UpdateOverview>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let channel = dymini_panel_core::UpdateChannel::parse(&body.channel).map_err(core_error)?;
    let window = body
        .maintenance_window
        .map(|w| w.trim().to_owned())
        .filter(|w| !w.is_empty());
    if let Some(window) = &window {
        dymini_panel_core::parse_maintenance_window(window)
            .map_err(|error| bad("invalid_window", error.to_string()))?;
    }
    let auto_security_update: bool = sqlx::query_scalar(
        r#"
        UPDATE panel_settings
        SET update_channel = $1, auto_update = $2, maintenance_window = $3,
            auto_security_update = COALESCE($4, auto_security_update), updated_at = now()
        WHERE id = TRUE
        RETURNING auto_security_update
        "#,
    )
    .bind(channel.as_str())
    .bind(body.auto_update)
    .bind(&window)
    .bind(body.auto_security_update)
    .fetch_one(&state.pool)
    .await
    .map_err(ApiError::database)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "panel.update_settings",
        "panel",
        None,
        json!({ "channel": channel.as_str(), "auto_update": body.auto_update, "auto_security_update": auto_security_update, "maintenance_window": window }),
        None,
    )
    .await;
    overview(State(state), auth).await
}

async fn apply(
    State(state): State<AppState>,
    auth: AuthUser,
    body: Option<Json<ApplyUpdate>>,
) -> Result<(StatusCode, Json<UpdateStarted>), ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let track = body.map(|Json(body)| body.track).unwrap_or_default();
    let id = update::apply_panel(&state, Some(auth.id), track)
        .await
        .map_err(apply_error)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "panel.update",
        "update",
        Some(&id.to_string()),
        json!({ "from_version": dymini_panel_core::VERSION, "track": track }),
        None,
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(UpdateStarted { history_id: id })))
}

async fn components(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<(StatusCode, Json<ComponentsStarted>), ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let queued = update::update_components(&state, Some(auth.id))
        .await
        .map_err(apply_error)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "panel.update_components",
        "update",
        None,
        json!({ "queued": queued, "to_version": dymini_panel_core::VERSION }),
        None,
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(ComponentsStarted { queued })))
}

async fn update_primary(
    State(state): State<AppState>,
    auth: AuthUser,
    axum::extract::Path(node): axum::extract::Path<Uuid>,
) -> Result<(StatusCode, Json<update::primary::PrimaryUpdateStarted>), ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let request = update::primary::queue(&state, node, auth.id)
        .await
        .map_err(apply_error)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "panel.update_primary",
        "server",
        Some(&node.to_string()),
        json!({"history_id":request.history_id,"to_version":dymini_panel_core::VERSION}),
        None,
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(request)))
}
