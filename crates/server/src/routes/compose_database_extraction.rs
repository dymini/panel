//! Transfer a running database to its own record without restarting it.

use std::path::Path as FilePath;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::Json;
use dymini_panel_core::dbconsole::ConsoleLogin;
use dymini_panel_core::{validate_compose_service, validate_name, ArchiveSource, Engine};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::audit;
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::nodes::driver_for;
use crate::stacks::{self, StackRow, StackSpec};
use crate::state::AppState;

use super::catalog::{
    bad, conflict, core_error, is_unique, load_service_view, not_found, ServiceView,
};
use super::compose_databases::{resolve_container, ComposeDatabase};
use super::{databases, db_console};

pub fn router() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/v1/services/{id}/stack/databases/{component}/extraction",
        get(preview).post(extract),
    )
}

#[derive(Serialize, ToSchema)]
pub struct ComposeDatabaseExtraction {
    pub database_id: Uuid,
    pub container_id: String,
    pub container_name: String,
    pub image: String,
    pub engine: String,
    pub port: u16,
    pub network_names: Vec<String>,
    pub storage_kind: String,
    pub storage_name: String,
    pub data_directory: String,
    /// Whether this database can run parallel HA standby replicas after extraction.
    pub ha_eligible: bool,
    /// Explanation when `ha_eligible` is false.
    pub ha_reason: Option<String>,
    /// True when the cluster has `auto_database_ha` enabled with >= 2 online primaries,
    /// so extracting without an explicit override will enable parallel HA automatically.
    pub auto_ha_will_enable: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct ExtractComposeDatabase {
    /// New service name in the stack's environment.
    pub name: String,
    /// The running container ID returned by the preview.
    pub expected_container_id: String,
    /// Optional explicit parallel HA choice after extraction (`true` enables HA right away,
    /// `false` opts out of auto-HA, omitted follows the cluster's `auto_database_ha` setting).
    #[serde(default)]
    pub enable_ha: Option<bool>,
}

struct Plan {
    preview: ComposeDatabaseExtraction,
    runtime: dymini_panel_core::ComposeDatabaseRuntime,
    storage: ArchiveSource,
    storage_is_data_root: bool,
    stack_spec: StackSpec,
    version: String,
}

async fn preview(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((stack_id, component)): Path<(Uuid, String)>,
) -> Result<Json<ComposeDatabaseExtraction>, ApiError> {
    auth.require_admin()?;
    validate_compose_service(&component).map_err(core_error)?;
    let stack = stacks::load(&state, stack_id).await?;
    let connection = sqlx::query_as::<_, ComposeDatabase>(
        "SELECT * FROM compose_databases WHERE stack_id = $1 AND service_name = $2",
    )
    .bind(stack_id)
    .bind(&component)
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| not_found("Connect the Compose database before extracting it."))?;
    Ok(Json(plan(&state, stack, &connection).await?.preview))
}

async fn plan(
    state: &AppState,
    stack: StackRow,
    connection: &ComposeDatabase,
) -> Result<Plan, ApiError> {
    if stack.status == "deploying" || stack.spec.compose_path.is_empty() {
        return Err(conflict(
            "stack_not_ready",
            "Deploy the source stack and wait for its current action to finish.",
        ));
    }
    if stack.spec.preview.is_some() {
        return Err(conflict(
            "preview_stack",
            "Extract the database from the main stack.",
        ));
    }
    let component = &connection.service_name;
    let routed = stacks::routed_services(state, stack.id, &stack.spec).await?;
    if routed.contains(component) {
        return Err(conflict(
            "database_routed",
            "Move any panel domains and the main service setting off this component before extracting it.",
        ));
    }
    let engine = Engine::parse(&connection.engine).map_err(core_error)?;
    let port = u16::try_from(connection.port)
        .map_err(|_| bad("invalid_port", "Invalid database port."))?;
    let driver = driver_for(state, stack.server_id).await?;
    let container_id = resolve_container(driver.as_ref(), &stack, component).await?;
    let runtime = driver
        .compose_database_runtime(&container_id, &stack.spec.project, component, port)
        .await
        .map_err(|_| {
            conflict(
                "database_runtime_unavailable",
                "Could not inspect the running database. For a remote server, update its agent and retry.",
            )
        })?;
    let login = ConsoleLogin {
        engine,
        database: connection.database_name.clone(),
        username: connection.username.clone(),
        password: connection.password(state)?,
    };
    let (data_directory, version) =
        db_console::inspect_compose_storage(driver, container_id.clone(), login, port).await?;
    let (storage, storage_is_data_root) = data_storage(&runtime, &data_directory)?;
    let (storage_kind, storage_name) = match &storage {
        ArchiveSource::Volume { name } => ("volume".to_owned(), name.clone()),
        ArchiveSource::HostPath { path } => ("bind".to_owned(), path.clone()),
    };
    let mut stack_spec = stack.spec;
    stack_spec
        .detached_databases
        .push(runtime.resources.clone());
    if stack_spec.source == "inline" {
        stack_spec.compose_yaml = dymini_panel_core::detach_compose_databases(
            &stack_spec.compose_yaml,
            &stack_spec.detached_databases,
        )
        .map_err(core_error)?;
    }
    stacks::replan(&mut stack_spec, &routed)?;
    let server_kind = crate::nodes::server_kind(state, stack.server_id).await?;
    let ha_reason = crate::database_ha::eligibility_reason(
        "database",
        &server_kind,
        &json!({ "engine": connection.engine }),
    );
    let ha_eligible = ha_reason.is_none();
    let auto_ha_will_enable = if ha_eligible {
        let auto_enabled: bool =
            sqlx::query_scalar("SELECT auto_database_ha FROM panel_settings WHERE id = TRUE")
                .fetch_one(&state.pool)
                .await
                .unwrap_or(false);
        let online_primaries: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM servers WHERE kind IN ('local', 'primary') AND status = 'online'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
        auto_enabled && online_primaries >= 2
    } else {
        false
    };
    Ok(Plan {
        preview: ComposeDatabaseExtraction {
            database_id: connection.id,
            container_id,
            container_name: runtime.name.clone(),
            image: runtime.image.clone(),
            engine: connection.engine.clone(),
            port,
            network_names: runtime.network_names.clone(),
            storage_kind,
            storage_name,
            data_directory,
            ha_eligible,
            ha_reason,
            auto_ha_will_enable,
        },
        runtime,
        storage,
        storage_is_data_root,
        stack_spec,
        version,
    })
}

fn data_storage(
    runtime: &dymini_panel_core::ComposeDatabaseRuntime,
    data_directory: &str,
) -> Result<(ArchiveSource, bool), ApiError> {
    let path = FilePath::new(data_directory);
    runtime
        .mounts
        .iter()
        .filter(|mount| path.is_absolute() && path.starts_with(&mount.target))
        .max_by_key(|mount| FilePath::new(&mount.target).components().count())
        .filter(|mount| mount.writable)
        .and_then(|mount| {
            let source = mount.source.clone()?;
            Some((source, path == FilePath::new(&mount.target)))
        })
        .ok_or_else(|| {
            conflict(
                "database_storage_unavailable",
                "The database data directory needs a writable Docker volume or host mount before extraction.",
            )
        })
}

async fn extract(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((stack_id, component)): Path<(Uuid, String)>,
    Json(body): Json<ExtractComposeDatabase>,
) -> Result<Json<ServiceView>, ApiError> {
    auth.require_admin()?;
    auth.require_write()?;
    validate_name(&body.name).map_err(core_error)?;
    validate_compose_service(&component).map_err(core_error)?;
    let mut tx = state.pool.begin().await.map_err(ApiError::database)?;
    let environment_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT environment_id FROM services WHERE id = $1 AND kind = 'compose' FOR UPDATE",
    )
    .bind(stack_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| not_found("Compose stack not found."))?;
    if let Some((id, name)) = sqlx::query_as::<_, (Uuid, Option<String>)>(
        "SELECT x.database_id, s.name FROM compose_database_extractions x
         LEFT JOIN services s ON s.id = x.database_id
         WHERE x.stack_id = $1 AND x.component = $2",
    )
    .bind(stack_id)
    .bind(&component)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::database)?
    {
        if name.as_deref() == Some(body.name.as_str()) {
            tx.commit().await.map_err(ApiError::database)?;
            return Ok(Json(load_service_view(&state, id).await?));
        }
        return Err(conflict(
            "already_extracted",
            "This database has already been extracted.",
        ));
    }
    let stack = stacks::load(&state, stack_id).await?;
    let server_id = stack.server_id;
    let connection = sqlx::query_as::<_, ComposeDatabase>(
        "SELECT * FROM compose_databases WHERE stack_id = $1 AND service_name = $2 FOR UPDATE",
    )
    .bind(stack_id)
    .bind(&component)
    .fetch_optional(&mut *tx)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| not_found("Connect the Compose database before extracting it."))?;
    let plan = plan(&state, stack, &connection).await?;
    if plan.preview.container_id != body.expected_container_id {
        return Err(conflict(
            "database_container_changed",
            "The database container changed. Review a new preview.",
        ));
    }
    if body.enable_ha == Some(true) && !plan.preview.ha_eligible {
        return Err(bad(
            "ha_ineligible",
            plan.preview
                .ha_reason
                .clone()
                .unwrap_or_else(|| "This database cannot be enabled for parallel HA.".into()),
        ));
    }
    let id = connection.id;
    let volume = match &plan.storage {
        ArchiveSource::Volume { name } => Some(name.as_str()),
        ArchiveSource::HostPath { .. } => None,
    };
    let spec = json!({
        "engine": connection.engine,
        "version": plan.version,
        "database": connection.database_name,
        "username": connection.username,
        "container": plan.runtime.name,
        "volume": volume,
        "storage": plan.storage,
        "storage_is_data_root": plan.storage_is_data_root,
        "data_directory": plan.preview.data_directory,
        "port": plan.preview.port,
        "public_port": plan.runtime.public_port,
        "image": plan.runtime.image,
        "adopted": true,
        "origin_stack_id": stack_id,
        "origin_component": component,
    });
    sqlx::query(
        "INSERT INTO services
            (id, environment_id, server_id, name, kind, status, spec, source_type,
             current_container_id, current_image)
         VALUES ($1, $2, $3, $4, 'database', 'running', $5, 'database', $6, $7)",
    )
    .bind(id)
    .bind(environment_id)
    .bind(server_id)
    .bind(&body.name)
    .bind(spec)
    .bind(&plan.preview.container_id)
    .bind(&plan.preview.image)
    .execute(&mut *tx)
    .await
    .map_err(|error| {
        if is_unique(&error) {
            conflict("name_taken", "That service name is already in use.")
        } else {
            ApiError::database(error)
        }
    })?;
    let engine = Engine::parse(&connection.engine).map_err(core_error)?;
    sqlx::query(
        "INSERT INTO env_vars (service_id, key, value_enc, is_build_secret)
         SELECT id, $2, password_enc, FALSE FROM compose_databases WHERE id = $1",
    )
    .bind(id)
    .bind(databases::password_key(engine))
    .execute(&mut *tx)
    .await
    .map_err(ApiError::database)?;
    sqlx::query(
        "INSERT INTO database_console_settings (service_id, agent_access, max_rows, timeout_secs, updated_at, updated_by)
         SELECT id, agent_access, max_rows, timeout_secs, COALESCE(settings_updated_at, now()), $2
         FROM compose_databases WHERE id = $1",
    )
    .bind(id)
    .bind(auth.id)
    .execute(&mut *tx)
    .await
    .map_err(ApiError::database)?;
    sqlx::query(
        "INSERT INTO compose_database_extractions (stack_id, component, database_id, resources)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(stack_id)
    .bind(&component)
    .bind(id)
    .bind(sqlx::types::Json(plan.runtime.resources))
    .execute(&mut *tx)
    .await
    .map_err(ApiError::database)?;
    sqlx::query("UPDATE services SET spec = spec || $2, updated_at = now() WHERE id = $1")
        .bind(stack_id)
        .bind(stacks::spec_json(&plan.stack_spec))
        .execute(&mut *tx)
        .await
        .map_err(ApiError::database)?;
    sqlx::query("DELETE FROM compose_databases WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(ApiError::database)?;
    tx.commit().await.map_err(ApiError::database)?;
    audit::record(
        &state.pool,
        Some(auth.id),
        "database.compose_extract",
        "service",
        Some(&id.to_string()),
        json!({"stack_id": stack_id, "component": component, "enable_ha": body.enable_ha}),
        None,
    )
    .await;

    // Optionally convert the extracted managed database directly into parallel HA.
    // If enabling HA fails, roll back safely to single-database standalone mode with the error recorded.
    match body.enable_ha {
        Some(true) => {
            if crate::nodes::is_self_server(&state, server_id)
                .await
                .unwrap_or(false)
            {
                let _ = state
                    .local_driver
                    .attach_to_proxy_network(&plan.runtime.name)
                    .await;
            }
            if let Err(error) = crate::database_ha::enable_ha(
                &state,
                id,
                "manual",
                Some(auth.id),
                Some("compose_extract"),
            )
            .await
            {
                let _ = crate::database_ha::rollback_ha_to_standalone(
                    &state,
                    id,
                    &error.public_message(),
                )
                .await;
            }
        }
        Some(false) => {
            let _ = sqlx::query(
                "UPDATE services SET ha_opt_out = TRUE, updated_at = now() WHERE id = $1",
            )
            .bind(id)
            .execute(&state.pool)
            .await;
        }
        None => {
            if plan.preview.auto_ha_will_enable
                && crate::nodes::is_self_server(&state, server_id)
                    .await
                    .unwrap_or(false)
            {
                let _ = state
                    .local_driver
                    .attach_to_proxy_network(&plan.runtime.name)
                    .await;
            }
            crate::database_ha::maybe_auto_enable_new_database(&state, id).await;
        }
    }

    Ok(Json(load_service_view(&state, id).await?))
}
