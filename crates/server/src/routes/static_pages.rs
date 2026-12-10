//! Management of static page hosts and their HTML documents.
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    routing::get,
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::routes::catalog::{bad, conflict, core_error, is_unique, not_found};
use crate::{audit, auth::AuthUser, error::ApiError, publish, state::AppState};

#[derive(Serialize, sqlx::FromRow, ToSchema)]
pub struct StaticHost {
    pub id: Uuid,
    pub host: String,
    pub mode: String,
    pub routing_mode: String,
    pub ssl_mode: String,
    pub certificate_id: Option<Uuid>,
}

#[derive(Deserialize, ToSchema)]
pub struct SaveStaticHost {
    pub host: String,
    /// Either dedicated or shared; the mode cannot be changed after creation.
    pub mode: String,
    pub routing_mode: String,
    pub ssl_mode: String,
    pub certificate_id: Option<Uuid>,
    pub overwrite_dns: Option<bool>,
}

#[derive(Serialize, sqlx::FromRow, ToSchema)]
pub struct StaticPage {
    pub id: Uuid,
    pub host_id: Uuid,
    pub mode: String,
    pub slug: String,
    pub name: String,
    pub html: String,
}

#[derive(Serialize, sqlx::FromRow, ToSchema)]
pub struct StaticPageSummary {
    pub id: Uuid,
    pub host_id: Uuid,
    pub mode: String,
    pub slug: String,
    pub name: String,
}

#[derive(Deserialize, ToSchema)]
pub struct SaveStaticPage {
    pub host_id: Uuid,
    pub slug: String,
    pub name: String,
    pub html: String,
}

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/static-page-hosts", get(hosts).post(create_host))
        .route(
            "/api/v1/static-page-hosts/{id}",
            axum::routing::put(update_host).delete(delete_host),
        )
        .route("/api/v1/static-pages", get(pages).post(create_page))
        .route(
            "/api/v1/static-pages/{id}",
            get(get_page).put(update_page).delete(delete_page),
        )
        // JSON may encode a single HTML byte as a six-byte escape sequence.
        .layer(DefaultBodyLimit::max(12_600_000))
}

async fn hosts(
    State(state): State<AppState>,
    _auth: AuthUser,
) -> Result<Json<Vec<StaticHost>>, ApiError> {
    let rows = sqlx::query_as("SELECT id, host, mode, routing_mode, ssl_mode, certificate_id FROM static_page_hosts ORDER BY host")
        .fetch_all(&state.pool).await.map_err(ApiError::database)?;
    Ok(Json(rows))
}

async fn pages(
    State(state): State<AppState>,
    _auth: AuthUser,
) -> Result<Json<Vec<StaticPageSummary>>, ApiError> {
    let rows =
        sqlx::query_as("SELECT id, host_id, mode, slug, name FROM static_pages ORDER BY name, id")
            .fetch_all(&state.pool)
            .await
            .map_err(ApiError::database)?;
    Ok(Json(rows))
}

async fn get_page(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<StaticPage>, ApiError> {
    let page =
        sqlx::query_as("SELECT id, host_id, mode, slug, name, html FROM static_pages WHERE id=$1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(ApiError::database)?
            .ok_or_else(|| not_found("static page not found"))?;
    Ok(Json(page))
}

async fn validate_host(
    state: &AppState,
    body: &SaveStaticHost,
    id: Option<Uuid>,
) -> Result<String, ApiError> {
    let host = body.host.trim().to_ascii_lowercase();
    dymini_panel_core::validate_host(&host).map_err(core_error)?;
    if !matches!(body.mode.as_str(), "dedicated" | "shared") {
        return Err(bad("invalid", "mode must be dedicated or shared"));
    }
    if !matches!(body.routing_mode.as_str(), "direct" | "cloudflare") {
        return Err(bad("invalid", "routing_mode must be direct or cloudflare"));
    }
    publish::tls_mode(&body.ssl_mode)?;
    if body.ssl_mode == "custom" && body.certificate_id.is_none() {
        return Err(bad("invalid", "a custom certificate is required"));
    }
    if let Some(cert) = body.certificate_id {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM certificates WHERE id=$1)")
                .bind(cert)
                .fetch_one(&state.pool)
                .await
                .map_err(ApiError::database)?;
        if !exists {
            return Err(not_found("certificate not found"));
        }
    }
    let taken: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM domains WHERE lower(host)=$1 UNION ALL SELECT 1 FROM panel_settings WHERE lower(panel_domain)=$1 UNION ALL SELECT 1 FROM access_settings WHERE lower(portal_host)=$1 UNION ALL SELECT 1 FROM static_page_hosts WHERE host=$1 AND id<>$2)")
        .bind(&host).bind(id.unwrap_or(Uuid::nil())).fetch_one(&state.pool).await.map_err(ApiError::database)?;
    if taken {
        return Err(conflict("domain_taken", "hostname is already in use"));
    }
    if body.routing_mode == "cloudflare" {
        let settings = crate::cloudflare::load(&state.pool).await?;
        if settings.api_token_enc.is_none() {
            return Err(bad(
                "cloudflare_unavailable",
                "save Cloudflare credentials first",
            ));
        }
        let zones = crate::cloudflare_zones::list(&state.pool).await?;
        crate::cloudflare_zones::resolve(&zones, &host)?;
        if !settings.tunnel_published || settings.tunnel_id.is_none() {
            let ip: Option<String> =
                sqlx::query_scalar("SELECT public_ip FROM servers WHERE kind='local' LIMIT 1")
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(ApiError::database)?
                    .flatten();
            crate::domain_routing::public_ip(ip.as_deref())?;
        }
        crate::domain_routing::check_conflicts(
            state,
            &host,
            &body.routing_mode,
            body.overwrite_dns.unwrap_or(false),
        )
        .await?;
    }
    Ok(host)
}

pub(crate) async fn ensure_not_static(pool: &PgPool, host: &str) -> Result<(), ApiError> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM static_page_hosts WHERE host=lower($1))")
            .bind(host)
            .fetch_one(pool)
            .await
            .map_err(ApiError::database)?;
    if exists {
        return Err(conflict("domain_taken", "hostname belongs to static pages"));
    }
    Ok(())
}

fn db_error(error: sqlx::Error) -> ApiError {
    if is_unique(&error) {
        conflict(
            "already_exists",
            "hostname, shared host, or page slug already exists",
        )
    } else {
        ApiError::database(error)
    }
}

async fn create_host(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(body): Json<SaveStaticHost>,
) -> Result<(StatusCode, Json<StaticHost>), ApiError> {
    auth.require_write()?;
    let host = validate_host(&state, &body, None).await?;
    let row = sqlx::query_as("INSERT INTO static_page_hosts (host, mode, routing_mode, ssl_mode, certificate_id) VALUES ($1,$2,$3,$4,$5) RETURNING id, host, mode, routing_mode, ssl_mode, certificate_id")
        .bind(&host).bind(&body.mode).bind(&body.routing_mode).bind(&body.ssl_mode).bind(body.certificate_id).fetch_one(&state.pool).await.map_err(db_error)?;
    let row: StaticHost = row;
    audit::record(
        &state.pool,
        Some(auth.id),
        "static_host.create",
        "static_host",
        Some(&row.id.to_string()),
        serde_json::json!({"host":host}),
        None,
    )
    .await;
    publish::publish_local_with_dns(&state, body.overwrite_dns.unwrap_or(false), Some(&host))
        .await?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn update_host(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<SaveStaticHost>,
) -> Result<Json<StaticHost>, ApiError> {
    auth.require_write()?;
    let mode: String = sqlx::query_scalar("SELECT mode FROM static_page_hosts WHERE id=$1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?
        .ok_or_else(|| not_found("static host not found"))?;
    if mode != body.mode {
        return Err(bad("invalid", "host mode cannot be changed"));
    }
    let host = validate_host(&state, &body, Some(id)).await?;
    let row = sqlx::query_as("UPDATE static_page_hosts SET host=$2,routing_mode=$3,ssl_mode=$4,certificate_id=$5 WHERE id=$1 RETURNING id,host,mode,routing_mode,ssl_mode,certificate_id")
        .bind(id).bind(&host).bind(&body.routing_mode).bind(&body.ssl_mode).bind(body.certificate_id).fetch_one(&state.pool).await.map_err(db_error)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "static_host.update",
        "static_host",
        Some(&id.to_string()),
        serde_json::json!({"host":host}),
        None,
    )
    .await;
    publish::publish_local_with_dns(&state, body.overwrite_dns.unwrap_or(false), Some(&host))
        .await?;
    Ok(Json(row))
}

async fn delete_host(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    auth.require_write()?;
    let result = sqlx::query("DELETE FROM static_page_hosts WHERE id=$1")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
    if result.rows_affected() == 0 {
        return Err(not_found("static host not found"));
    }
    audit::record(
        &state.pool,
        Some(auth.id),
        "static_host.delete",
        "static_host",
        Some(&id.to_string()),
        serde_json::json!({}),
        None,
    )
    .await;
    publish::publish_local(&state).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn validate_page(state: &AppState, body: &SaveStaticPage) -> Result<String, ApiError> {
    let mode: String = sqlx::query_scalar("SELECT mode FROM static_page_hosts WHERE id=$1")
        .bind(body.host_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?
        .ok_or_else(|| not_found("static host not found"))?;
    if body.name.trim().is_empty()
        || body.name.trim().chars().count() > 200
        || body.html.len() > 2_097_152
        || body.name.contains('\0')
        || body.html.contains('\0')
    {
        return Err(bad(
            "invalid",
            "name must be 1-200 characters and HTML at most 2 MiB; neither may contain NUL",
        ));
    }
    if mode == "dedicated" && !body.slug.is_empty() {
        return Err(bad("invalid", "dedicated pages cannot have a slug"));
    }
    if mode == "shared"
        && (body.slug.is_empty()
            || body.slug.len() > 100
            || body.slug.split('-').any(|part| {
                part.is_empty()
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            }))
    {
        return Err(bad(
            "invalid",
            "slug must contain lowercase letters, numbers, and single hyphens",
        ));
    }
    Ok(mode)
}

async fn create_page(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(body): Json<SaveStaticPage>,
) -> Result<(StatusCode, Json<StaticPage>), ApiError> {
    auth.require_write()?;
    let mode = validate_page(&state, &body).await?;
    let row: StaticPage = sqlx::query_as("INSERT INTO static_pages (host_id,mode,slug,name,html) VALUES ($1,$2,$3,$4,$5) RETURNING id,host_id,mode,slug,name,html")
        .bind(body.host_id).bind(mode).bind(&body.slug).bind(body.name.trim()).bind(&body.html).fetch_one(&state.pool).await.map_err(db_error)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "static_page.create",
        "static_page",
        Some(&row.id.to_string()),
        serde_json::json!({"name":row.name}),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn update_page(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<SaveStaticPage>,
) -> Result<Json<StaticPage>, ApiError> {
    auth.require_write()?;
    let mode = validate_page(&state, &body).await?;
    let row: StaticPage = sqlx::query_as("UPDATE static_pages SET host_id=$2,mode=$3,slug=$4,name=$5,html=$6,updated_at=now() WHERE id=$1 RETURNING id,host_id,mode,slug,name,html")
        .bind(id).bind(body.host_id).bind(mode).bind(&body.slug).bind(body.name.trim()).bind(&body.html).fetch_optional(&state.pool).await.map_err(db_error)?.ok_or_else(|| not_found("static page not found"))?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "static_page.update",
        "static_page",
        Some(&id.to_string()),
        serde_json::json!({"name":row.name}),
        None,
    )
    .await;
    Ok(Json(row))
}

async fn delete_page(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    auth.require_write()?;
    let result = sqlx::query("DELETE FROM static_pages WHERE id=$1")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
    if result.rows_affected() == 0 {
        return Err(not_found("static page not found"));
    }
    audit::record(
        &state.pool,
        Some(auth.id),
        "static_page.delete",
        "static_page",
        Some(&id.to_string()),
        serde_json::json!({}),
        None,
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
