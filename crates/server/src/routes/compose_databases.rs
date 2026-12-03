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
use crate::nodes::driver_for;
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
    /// Independent database service created by extracting the component.
    pub detached_service_id: Option<Uuid>,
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
    /// postgres, mysql, mariadb, mongo, or redis. To change the engine, disconnect first.
    pub engine: String,
    /// Default database for SQL and MongoDB. Omit to use runtime discovery.
    pub database: Option<String>,
    /// Database login. Redis defaults to the default ACL user.
    pub username: Option<String>,
    /// TCP port inside the container. Defaults to the engine's standard port.
    pub port: Option<u16>,
    /// Omit to retain the saved password. An empty string selects passwordless authentication.
    pub password: Option<String>,
    /// Discover and test credentials from the running container's environment.
    /// Explicit database and username fields override the environment defaults.
    pub use_runtime_credentials: Option<bool>,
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
        "mariadb" => Some("mariadb".into()),
        "mysql" => Some("mysql".into()),
        "mongo" | "mongodb" => Some("mongo".into()),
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
                detached_service_id: None,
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
                detached_service_id: None,
            }),
    );
    let detached = sqlx::query_as::<_, (String, Uuid, Option<String>, Option<String>)>(
        "SELECT x.component, s.id, s.spec->>'image', s.spec->>'engine'
         FROM compose_database_extractions x JOIN services s ON s.id = x.database_id
         WHERE x.stack_id = $1",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    components.extend(
        detached
            .into_iter()
            .map(|(name, id, image, engine)| ComposeComponent {
                name,
                image,
                present: false,
                suggested_engine: engine,
                suggested_database: None,
                suggested_username: None,
                database: None,
                detached_service_id: Some(id),
            }),
    );
    components.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(components))
}

async fn save(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((stack_id, component)): Path<(Uuid, String)>,
    Json(mut body): Json<SaveComposeDatabase>,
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
    let automatic = body.use_runtime_credentials.unwrap_or(false);
    if automatic {
        if body.password.is_some() {
            return Err(bad(
                "conflicting_credentials",
                "Choose either a manual password or the container environment.",
            ));
        }
        let driver = driver_for(&state, stack.server_id).await?;
        let container = resolve_container(driver.as_ref(), &stack, &component).await?;
        apply_runtime_credentials(driver.as_ref(), &container, engine, &mut body).await?;
        let (database, username, port) = connection_fields(engine, &body)?;
        super::db_console::verify_compose_login(
            driver,
            container,
            dymini_panel_core::dbconsole::ConsoleLogin {
                engine,
                database: database.to_owned(),
                username: username.to_owned(),
                password: body.password.clone().unwrap_or_default(),
            },
            port,
        )
        .await?;
    }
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
    let mut tx = state.pool.begin().await.map_err(ApiError::database)?;
    sqlx::query("SELECT id FROM services WHERE id = $1 FOR UPDATE")
        .bind(stack_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(ApiError::database)?
        .ok_or_else(|| not_found("Compose stack not found."))?;
    let detached = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM compose_database_extractions WHERE stack_id = $1 AND component = $2)",
    )
    .bind(stack_id)
    .bind(&component)
    .fetch_one(&mut *tx)
    .await
    .map_err(ApiError::database)?;
    if detached {
        return Err(conflict(
            "already_extracted",
            "This database has already been extracted.",
        ));
    }
    let saved = sqlx::query_as::<_, ComposeDatabase>(
        r#"
        INSERT INTO compose_databases
            (id, stack_id, service_name, engine, database_name, username, port, password_enc)
        VALUES ($1, $2, $3, $4, $5, $6, $7, COALESCE($8::bytea, $9))
        ON CONFLICT (stack_id, service_name) DO UPDATE
        SET database_name = EXCLUDED.database_name, username = EXCLUDED.username, port = EXCLUDED.port,
            password_enc = COALESCE($8, compose_databases.password_enc)
        WHERE compose_databases.engine = EXCLUDED.engine
          AND (NOT $10 OR compose_databases.agent_access = 'off')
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
    .bind(automatic && auth.via_mcp)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| {
        conflict(
            "database_identity_changed",
            if automatic && auth.via_mcp {
                "Automatic credentials require agent data access to be off and the engine to match."
            } else {
                "Disconnect before changing the engine"
            },
        )
    })?;
    tx.commit().await.map_err(ApiError::database)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "database.compose_save",
        "service",
        Some(&stack_id.to_string()),
        json!({
            "component": component, "database_id": saved.id,
            "engine": engine.as_str(), "runtime_credentials": automatic
        }),
        None,
    )
    .await;
    Ok(Json(saved.view()))
}

async fn apply_runtime_credentials(
    driver: &dyn NodeDriver,
    container: &str,
    engine: Engine,
    body: &mut SaveComposeDatabase,
) -> Result<(), ApiError> {
    // Docker exec sees the resolved container environment, including env_file,
    // Compose interpolation, and environment inherited from the image.
    // Keep the command fixed and preserve newlines and whitespace in passwords.
    let script = match engine {
        Engine::Postgres => {
            r#"printf '%s\000%s\000%s\000' "${POSTGRES_USER:-postgres}" "${POSTGRES_DB:-${POSTGRES_USER:-postgres}}" "${POSTGRES_PASSWORD:-${PGPASSWORD:-}}""#
        }
        Engine::Mysql | Engine::Mariadb => {
            r#"login=${MARIADB_USER:-${MYSQL_USER:-root}}
if [ "${1:-$login}" = root ]; then
    secret=${MARIADB_ROOT_PASSWORD:-${MYSQL_ROOT_PASSWORD:-}}
else
    secret=${MARIADB_PASSWORD:-${MYSQL_PASSWORD:-}}
fi
printf '%s\000%s\000%s\000' "$login" "${MARIADB_DATABASE:-${MYSQL_DATABASE:-mysql}}" "$secret""#
        }
        Engine::Mongo => {
            r#"printf '%s\000%s\000%s\000' "${MONGO_INITDB_ROOT_USERNAME:-root}" "${MONGO_INITDB_DATABASE:-admin}" "${MONGO_INITDB_ROOT_PASSWORD:-}""#
        }
        Engine::Redis => {
            r#"printf '%s\000\000%s\000' "${REDIS_USERNAME:-}" "${REDIS_PASSWORD:-${REDISCLI_AUTH:-}}""#
        }
    };
    let failed = || {
        conflict(
            "runtime_credentials_unavailable",
            "Could not read database credentials from the container. Enter the login manually.",
        )
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        driver.exec(
            container,
            vec![
                "sh".into(),
                "-c".into(),
                script.into(),
                "dymini-panel".into(),
                body.username.clone().unwrap_or_default(),
            ],
        ),
    )
    .await
    .map_err(|_| failed())?
    .map_err(|_| failed())?;
    if result.exit_code != 0 {
        return Err(failed());
    }
    let mut fields = result.output.split('\0');
    let (Some(username), Some(database), Some(password), Some(""), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(failed());
    };
    let startup_password = if engine == Engine::Redis && password.is_empty() {
        // Compose can substitute a stack variable directly into --requirepass
        // without adding it to the process environment.
        driver
            .redis_startup_password(container)
            .await
            .unwrap_or_default()
    } else {
        None
    };
    let password = startup_password.as_deref().unwrap_or(password);
    if password.len() > 4096 {
        return Err(failed());
    }
    body.username.get_or_insert_with(|| username.to_owned());
    body.database.get_or_insert_with(|| database.to_owned());
    body.password = Some(password.to_owned());
    Ok(())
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
    let database = match engine {
        Engine::Redis if username.is_empty() || valid_login_name(username) => "",
        Engine::Redis => return Err(bad("invalid_login", "Invalid Redis ACL username")),
        _ if valid_login_name(database) && valid_login_name(username) => database,
        _ => return Err(bad(
            "invalid_login",
            "Enter a database and username using letters, digits, underscores, dots or hyphens.",
        )),
    };
    let port = body.port.unwrap_or_else(|| engine.port());
    if port == 0 {
        return Err(bad("invalid_port", "port must be 1 to 65535"));
    }
    Ok((database, username, port))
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
