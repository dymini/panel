//! Database console connections to instances whose lifecycle belongs to Compose.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::Json;
use chrono::{DateTime, Utc};
use dymini_panel_core::{
    compose_postgres_defaults, validate_compose_service, ContainerInfo, Engine, NodeDriver,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::audit;
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::stacks;
use crate::state::AppState;

use super::catalog::{bad, conflict, core_error, not_found};

pub fn router() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/v1/services/{id}/stack/components", get(components))
        .route(
            "/api/v1/services/{id}/stack/databases/{component}",
            put(save).delete(remove),
        )
}

#[derive(Serialize, ToSchema)]
pub struct ComposeComponent {
    pub name: String,
    pub image: Option<String>,
    /// Whether the service is still present in the Compose file.
    pub present: bool,
    /// Suggested engine, when known from an unambiguous image name.
    pub suggested_engine: Option<String>,
    /// Suggested PostgreSQL database from the Compose service's environment.
    pub suggested_database: Option<String>,
    /// Suggested PostgreSQL username from the Compose service's environment.
    pub suggested_username: Option<String>,
    pub database: Option<ComposeDatabaseView>,
}

#[derive(Serialize, ToSchema)]
pub struct ComposeDatabaseView {
    /// Use this ID with /services/{id}/db and as service_id for database metrics.
    pub id: Uuid,
    pub engine: String,
    pub database: String,
    pub username: String,
    pub port: i32,
}

#[derive(Deserialize, ToSchema)]
pub struct SaveComposeDatabase {
    /// postgres or redis. To change the engine, disconnect first.
    pub engine: String,
    /// Required for Postgres. Redis uses the database index in console requests.
    pub database: Option<String>,
    /// PostgreSQL login or Redis ACL user. Redis defaults to the default user.
    pub username: Option<String>,
    /// TCP port inside the container. Defaults to 5432 or 6379.
    pub port: Option<u16>,
    /// Omit to retain the saved password. An empty string selects passwordless authentication.
    pub password: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(super) struct ComposeDatabase {
    pub id: Uuid,
    pub stack_id: Uuid,
    pub service_name: String,
    pub engine: String,
    pub database_name: String,
    pub username: String,
    pub port: i32,
    password_enc: Vec<u8>,
    pub agent_access: String,
    pub max_rows: i32,
    pub timeout_secs: i32,
    pub settings_updated_at: Option<DateTime<Utc>>,
}

impl ComposeDatabase {
    fn view(&self) -> ComposeDatabaseView {
        ComposeDatabaseView {
            id: self.id,
            engine: self.engine.clone(),
            database: self.database_name.clone(),
            username: self.username.clone(),
            port: self.port,
        }
    }

    pub fn password(&self, state: &AppState) -> Result<String, ApiError> {
        let bytes = state.cipher.decrypt(&self.password_enc).map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "crypto_error",
                "stored database password could not be decrypted",
            )
        })?;
        String::from_utf8(bytes).map_err(|_| bad("invalid_password", "invalid stored password"))
    }
}

pub(super) async fn find(state: &AppState, id: Uuid) -> Result<Option<ComposeDatabase>, ApiError> {
    sqlx::query_as("SELECT * FROM compose_databases WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)
}

fn suggested_engine(image: &str) -> Option<String> {
    // Ignore the registry, tag and digest. An unresolved Compose variable
    // may refer to any image.
    if image.contains('$') {
        return None;
    }
    let name = image.rsplit('/').next()?.split([':', '@']).next()?;
    match name {
        "postgres" | "postgresql" | "timescaledb" | "postgis" => Some("postgres".into()),
        "redis" => Some("redis".into()),
        _ => None,
    }
}

async fn components(
    State(state): State<AppState>,
    _auth: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<Vec<ComposeComponent>>, ApiError> {
    let stack = stacks::load(&state, id).await?;
    let mut databases =
        sqlx::query_as::<_, ComposeDatabase>("SELECT * FROM compose_databases WHERE stack_id = $1")
            .bind(id)
            .fetch_all(&state.pool)
            .await
            .map_err(ApiError::database)?
            .into_iter()
            .map(|database| (database.service_name.clone(), database.view()))
            .collect::<std::collections::HashMap<_, _>>();
    let mut defaults = compose_postgres_defaults(&stack.spec.generated_yaml);
    let mut components: Vec<_> = stack
        .spec
        .services
        .into_iter()
        .map(|service| {
            let hint = defaults.remove(&service.name).unwrap_or_default();
            ComposeComponent {
                suggested_engine: service.image.as_deref().and_then(suggested_engine),
                suggested_database: hint.database.filter(|name| valid_login_name(name)),
                suggested_username: hint.username.filter(|name| valid_login_name(name)),
                database: databases.remove(&service.name),
                name: service.name,
                present: true,
                image: service.image,
            }
        })
        .collect();
    // Keep the saved connection visible for removal when a service is renamed
    // or removed from the Compose file.
    components.extend(
        databases
            .into_iter()
            .map(|(name, database)| ComposeComponent {
                name,
                image: None,
                present: false,
                suggested_engine: None,
                suggested_database: None,
                suggested_username: None,
                database: Some(database),
            }),
    );
    components.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(components))
}

async fn save(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((stack_id, component)): Path<(Uuid, String)>,
    Json(body): Json<SaveComposeDatabase>,
) -> Result<Json<ComposeDatabaseView>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    validate_compose_service(&component).map_err(core_error)?;
    let stack = stacks::load(&state, stack_id).await?;
    if !stack
        .spec
        .services
        .iter()
        .any(|service| service.name == component)
    {
        return Err(not_found("Compose service is missing from the stack"));
    }
    let engine = Engine::parse(&body.engine).map_err(core_error)?;
    let (database, username, port) = connection_fields(engine, &body)?;
    let encrypted = body
        .password
        .as_deref()
        .map(|password| {
            if password.contains('\0') || password.len() > 4096 {
                return Err(bad(
                    "invalid_password",
                    "password must be at most 4096 bytes without NUL",
                ));
            }
            state
                .cipher
                .encrypt(password.as_bytes())
                .map_err(core_error)
        })
        .transpose()?;
    let empty = state.cipher.encrypt(b"").map_err(core_error)?;
    let saved = sqlx::query_as::<_, ComposeDatabase>(
        r#"
        INSERT INTO compose_databases
            (id, stack_id, service_name, engine, database_name, username, port, password_enc)
        VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8::bytea, $9))
        ON CONFLICT (stack_id, service_name) DO UPDATE
        SET database_name = EXCLUDED.database_name, username = EXCLUDED.username, port = EXCLUDED.port,
            password_enc = COALESCE($8, compose_databases.password_enc)
        WHERE compose_databases.engine = EXCLUDED.engine
        RETURNING *
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(stack_id)
    .bind(&component)
    .bind(engine.as_str())
    .bind(database)
    .bind(username)
    .bind(i32::from(port))
    .bind(encrypted)
    .bind(empty)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| {
        conflict(
            "database_identity_changed",
            "Disconnect before changing the engine",
        )
    })?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "database.compose_save",
        "service",
        Some(&stack_id.to_string()),
        json!({ "component": component, "database_id": saved.id, "engine": engine.as_str() }),
        None,
    )
    .await;
    Ok(Json(saved.view()))
}

fn valid_login_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"_.-".contains(&ch))
}

fn connection_fields(
    engine: Engine,
    body: &SaveComposeDatabase,
) -> Result<(&str, &str, u16), ApiError> {
    let username = body.username.as_deref().unwrap_or_default();
    let database = body.database.as_deref().unwrap_or_default();
    let result = match engine {
        Engine::Postgres if valid_login_name(database) && valid_login_name(username) => (database, username, 5432),
        Engine::Postgres => return Err(bad("invalid_login", "Postgres needs a database and username using letters, digits, underscores, dots or hyphens")),
        Engine::Redis if username.is_empty() || valid_login_name(username) => ("", username, 6379),
        Engine::Redis => return Err(bad("invalid_login", "Invalid Redis ACL username")),
        _ => return Err(bad("engine_unsupported", "Compose databases support Postgres and Redis")),
    };
    let port = body.port.unwrap_or(result.2);
    if port == 0 {
        return Err(bad("invalid_port", "port must be 1 to 65535"));
    }
    Ok((result.0, result.1, port))
}

async fn remove(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((stack_id, component)): Path<(Uuid, String)>,
) -> Result<StatusCode, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    let removed: Uuid = sqlx::query_scalar(
        "DELETE FROM compose_databases WHERE stack_id = $1 AND service_name = $2 RETURNING id",
    )
    .bind(stack_id)
    .bind(&component)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| not_found("Compose database connection not found"))?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "database.compose_remove",
        "service",
        Some(&stack_id.to_string()),
        json!({ "component": component, "database_id": removed }),
        None,
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn resolve_container(
    driver: &dyn NodeDriver,
    stack: &stacks::StackRow,
    component: &str,
) -> Result<String, ApiError> {
    if !stack
        .spec
        .services
        .iter()
        .any(|service| service.name == component)
    {
        return Err(conflict(
            "component_removed",
            "The service is missing from the Compose file",
        ));
    }
    let containers = driver.list_containers().await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "node",
            "Could not list running containers on the stack server",
        )
    })?;
    select_container(containers, &stack.spec.project, component)
}

fn select_container(
    containers: Vec<ContainerInfo>,
    project: &str,
    component: &str,
) -> Result<String, ApiError> {
    let mut matching = containers.into_iter().filter(|container| {
        let label = |name| container.labels.get(name).map(String::as_str);
        label("com.docker.compose.project") == Some(project)
            && label("com.docker.compose.service") == Some(component)
            && label("com.docker.compose.oneoff")
                .is_some_and(|value| value.eq_ignore_ascii_case("false"))
    });
    let container = matching.next().ok_or_else(|| {
        conflict(
            "not_running",
            "Start the Compose stack to use this database",
        )
    })?;
    if matching.next().is_some() {
        return Err(conflict(
            "multiple_instances",
            "Only one running container is supported per Compose database",
        ));
    }
    Ok(container.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(id: &str, project: &str, service: &str, oneoff: &str) -> ContainerInfo {
        ContainerInfo {
            id: id.into(),
            name: format!("{project}-{service}"),
            image: "redis:7".into(),
            labels: [
                ("com.docker.compose.project".into(), project.into()),
                ("com.docker.compose.service".into(), service.into()),
                ("com.docker.compose.oneoff".into(), oneoff.into()),
            ]
            .into(),
        }
    }

    #[test]
    fn resolution_scopes_service_to_project_and_requires_one_main_container() {
        let running = vec![
            container("unrelated-project", "another", "redis", "False"),
            container("unrelated-service", "website", "other", "False"),
            container("one-off", "website", "redis", "True"),
            container("current", "website", "redis", "False"),
        ];
        assert_eq!(
            select_container(running.clone(), "website", "redis").unwrap(),
            "current"
        );
        assert!(select_container(running.clone(), "website", "missing").is_err());
        let mut scaled = running;
        scaled.push(container("replica", "website", "redis", "False"));
        assert!(select_container(scaled, "website", "redis").is_err());
    }
}
