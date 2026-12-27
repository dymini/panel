//! Compose stacks: one service row of kind `compose` that runs a whole
//! `docker compose` project.
//!
//! The user's compose file is kept as written in `spec.compose_yaml`. The
//! transformed file (project name, labels, proxy network) is stored in
//! `spec.generated_yaml` and written to the node next to a `.env` built from
//! the service's encrypted environment variables. Domains are routed by the
//! panel's Traefik file provider to the container named in `spec.containers`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use dymini_panel_core::{
    compose_image_env_vars, detach_compose_databases, redact, render_env_file, transform_compose,
    validate_branch, validate_compose_service, validate_git_url, validate_name, validate_rel_path,
    ComposeAction, ComposeOptions, DetachedComposeDatabase, LogSink, NodeDriver, RegistryAuth,
    MAX_COMPOSE_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::deploy::{load_deployment, DeploymentView};
use crate::error::ApiError;
use crate::nodes::{driver_for, server_kind};
use crate::routes::catalog::{bad, conflict, core_error, not_found};
use crate::state::AppState;

pub const COMPOSE_FILE: &str = "dymini-panel-compose.yml";

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct StackGit {
    pub provider_id: Uuid,
    pub repo: String,
    pub branch: String,
    /// Path of the compose file inside the repository.
    pub compose_file: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct StackServiceSpec {
    pub name: String,
    pub container: String,
    pub image: Option<String>,
    /// Built from a `build:` section instead of (or as well as) pulled.
    #[serde(default)]
    pub build: bool,
    pub routed: bool,
}

/// Stored in `services.spec` for compose services.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StackSpec {
    pub project: String,
    /// `inline` or `git`.
    pub source: String,
    /// The compose file as written by the user, or as last fetched from Git.
    pub compose_yaml: String,
    pub git: Option<StackGit>,
    pub template: Option<String>,
    pub main_service: Option<String>,
    pub generated_yaml: String,
    pub services: Vec<StackServiceSpec>,
    /// Compose service name to container name; read by the route publisher.
    pub containers: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    /// Generated file, relative to the node data directory. Empty until first written.
    pub compose_path: String,
    /// Plain Deploy also builds images that have a `build:` section.
    pub build_on_deploy: bool,
    /// A push to the Git source's branch deploys the stack (GitHub App providers).
    pub deploy_on_push: bool,
    /// Open pull requests against the branch get their own copy of this stack.
    pub preview_pull_requests: bool,
    /// Set on a copy created for one pull request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<StackPreview>,
    /// `None` means on. Host ports are not published, so two apps can listen on
    /// the same container port. Turn this off only when the app must bind a host port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_isolation: Option<bool>,
    /// Stored separately so a source refresh cannot overwrite a completed extraction.
    #[serde(skip)]
    pub detached_databases: Vec<DetachedComposeDatabase>,
}

/// A stack that exists only while a pull request is open.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StackPreview {
    pub parent_id: Uuid,
    pub number: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackAction {
    Up,
    /// Write `.env` and force-recreate only `main_service` (when set) so databases stay running.
    ApplyEnv,
    /// `up --build`: rebuild images from their `build:` sections, then start.
    Rebuild,
    /// `up --pull always`: fetch newer images, then start.
    Update,
    Down,
    Restart,
    Pull,
}

impl StackAction {
    pub fn parse(text: &str) -> Result<Self, ApiError> {
        match text {
            "up" => Ok(Self::Up),
            "apply-env" | "recreate" => Ok(Self::ApplyEnv),
            "rebuild" => Ok(Self::Rebuild),
            "update" => Ok(Self::Update),
            "down" => Ok(Self::Down),
            "restart" => Ok(Self::Restart),
            "pull" => Ok(Self::Pull),
            _ => Err(not_found("unknown stack action")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::ApplyEnv => "apply-env",
            Self::Rebuild => "rebuild",
            Self::Update => "update",
            Self::Down => "down",
            Self::Restart => "restart",
            Self::Pull => "pull",
        }
    }

    /// The compose command for this action; a stack that builds on deploy turns Up into a rebuild.
    fn compose(self, build_on_deploy: bool) -> ComposeAction {
        match self {
            Self::Up if build_on_deploy => ComposeAction::UpBuild,
            Self::Up | Self::ApplyEnv => ComposeAction::Up,
            Self::Rebuild => ComposeAction::UpBuild,
            Self::Update => ComposeAction::UpPull,
            Self::Down => ComposeAction::Down,
            Self::Restart => ComposeAction::Restart,
            Self::Pull => ComposeAction::Pull,
        }
    }

    fn writes_files(self) -> bool {
        matches!(
            self,
            Self::Up | Self::ApplyEnv | Self::Rebuild | Self::Update | Self::Pull
        )
    }

    /// Brings containers up, so a failure leaves the service failed.
    fn starts(self) -> bool {
        matches!(
            self,
            Self::Up | Self::ApplyEnv | Self::Rebuild | Self::Update
        )
    }

    /// Talks to registries, so saved logins apply.
    fn pulls(self) -> bool {
        matches!(self, Self::Up | Self::Rebuild | Self::Update | Self::Pull)
    }
}

/// Compose actions that are running now, so one can be cancelled.
#[derive(Default)]
pub struct StackRuns {
    running: Mutex<HashMap<Uuid, StackRun>>,
}

struct StackRun {
    token: CancellationToken,
    /// Builds images on the panel host, so the load guard may stop it.
    local_build: bool,
    /// Why the action was stopped, when something other than a person stopped it.
    reason: Option<String>,
    /// Coalesced next start action queued while the current action is running.
    queued: Option<QueuedStackRun>,
}

#[derive(Debug, Clone)]
pub struct QueuedStackRun {
    pub deployment_id: Uuid,
    pub action: StackAction,
    pub local_build: bool,
}

/// Removes a stack from [`StackRuns`] when its action ends, however it ends.
pub struct RunGuard {
    runs: Arc<StackRuns>,
    id: Uuid,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Ok(mut running) = self.runs.running.lock() {
            running.remove(&self.id);
        }
    }
}

impl StackRuns {
    fn begin(self: &Arc<Self>, id: Uuid, local_build: bool) -> (CancellationToken, RunGuard) {
        let token = CancellationToken::new();
        if let Ok(mut running) = self.running.lock() {
            running.insert(
                id,
                StackRun {
                    token: token.clone(),
                    local_build,
                    reason: None,
                    queued: None,
                },
            );
        }
        (
            token,
            RunGuard {
                runs: self.clone(),
                id,
            },
        )
    }

    /// Queue `next` behind the currently running action for `id`, replacing any previously
    /// queued run (`Ok(Some(prev))`). Returns `Err(())` if no action is currently running in
    /// [`StackRuns`] for `id`.
    fn enqueue(&self, id: Uuid, next: QueuedStackRun) -> Result<Option<QueuedStackRun>, ()> {
        let mut running = self.running.lock().map_err(|_| ())?;
        let Some(run) = running.get_mut(&id) else {
            return Err(());
        };
        Ok(run.queued.replace(next))
    }

    /// Promote the queued run (if any) to the active run for `id` with a fresh
    /// [`CancellationToken`], keeping the existing [`RunGuard`] alive.
    fn advance(&self, id: Uuid) -> Option<(QueuedStackRun, CancellationToken)> {
        let mut running = self.running.lock().ok()?;
        let run = running.get_mut(&id)?;
        let next = run.queued.take()?;
        let token = CancellationToken::new();
        run.token = token.clone();
        run.local_build = next.local_build;
        run.reason = None;
        Some((next, token))
    }

    /// Take and clear any queued run for `id` without promoting it (used when the active
    /// run is cancelled).
    fn take_queued(&self, id: Uuid) -> Option<QueuedStackRun> {
        self.running
            .lock()
            .ok()
            .and_then(|mut running| running.get_mut(&id)?.queued.take())
    }

    /// Ask the running action of `id` to stop. False when nothing is running.
    pub fn cancel(&self, id: Uuid) -> bool {
        let token = self
            .running
            .lock()
            .ok()
            .and_then(|running| running.get(&id).map(|run| run.token.clone()));
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Stop every running action that builds images on the panel host, recording
    /// `reason` as the error of its deployment. Returns how many were stopped.
    pub fn stop_local_builds(&self, reason: &str) -> usize {
        let Ok(mut running) = self.running.lock() else {
            return 0;
        };
        let mut stopped = 0;
        for run in running.values_mut() {
            if run.local_build && !run.token.is_cancelled() {
                run.reason = Some(reason.to_owned());
                run.token.cancel();
                stopped += 1;
            }
        }
        stopped
    }

    /// `(running actions, of which build on the panel host)`.
    pub fn counts(&self) -> (usize, usize) {
        self.running.lock().map_or((0, 0), |running| {
            (
                running.len(),
                running.values().filter(|run| run.local_build).count(),
            )
        })
    }

    fn reason(&self, id: Uuid) -> Option<String> {
        self.running
            .lock()
            .ok()
            .and_then(|running| running.get(&id).and_then(|run| run.reason.clone()))
    }
}

/// Most output kept for one action; older lines are dropped and the log says so.
const MAX_LOG_BYTES: usize = 1024 * 1024;
const FLUSH_EVERY: Duration = Duration::from_secs(1);

/// The output of a running action, with secrets masked, written to the
/// deployment row while the action runs so the panel can follow it.
#[derive(Clone, Default)]
pub struct LiveLog {
    inner: Arc<Mutex<LogState>>,
}

#[derive(Default)]
struct LogState {
    text: String,
    dropped: bool,
    dirty: bool,
    secrets: Vec<String>,
}

impl LiveLog {
    /// Values to mask in everything pushed from now on.
    pub fn set_secrets(&self, secrets: Vec<String>) {
        if let Ok(mut state) = self.inner.lock() {
            state.secrets = secrets
                .into_iter()
                .filter(|value| value.len() >= 4)
                .collect();
        }
    }

    pub fn push(&self, text: &str) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        let masked = {
            let secrets: Vec<&str> = state.secrets.iter().map(String::as_str).collect();
            redact(text, &secrets)
        };
        state.text.push_str(&masked);
        state.dirty = true;
        if state.text.len() > MAX_LOG_BYTES + MAX_LOG_BYTES / 4 {
            let mut cut = state.text.len() - MAX_LOG_BYTES;
            while !state.text.is_char_boundary(cut) {
                cut += 1;
            }
            state.text.drain(..cut);
            state.dropped = true;
        }
    }

    pub fn snapshot(&self) -> String {
        match self.inner.lock() {
            Ok(state) if state.dropped => {
                format!("[earlier output was dropped]\n{}", state.text)
            }
            Ok(state) => state.text.clone(),
            Err(_) => String::new(),
        }
    }

    /// The whole log when something was added since the last call.
    fn take_dirty(&self) -> Option<String> {
        let changed = {
            let mut state = self.inner.lock().ok()?;
            std::mem::take(&mut state.dirty)
        };
        changed.then(|| self.snapshot())
    }
}

/// Write the log to the deployment row every second until the task is aborted.
fn spawn_flusher(
    state: &AppState,
    deployment_id: Uuid,
    log: &LiveLog,
) -> tokio::task::JoinHandle<()> {
    let pool = state.pool.clone();
    let log = log.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(FLUSH_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(text) = log.take_dirty() else {
                continue;
            };
            let written = sqlx::query!(
                r#"UPDATE deployments SET logs = $2 WHERE id = $1 AND status = 'running'"#,
                deployment_id,
                text
            )
            .execute(&pool)
            .await;
            if let Err(error) = written {
                tracing::warn!(%error, "could not store the live stack log");
            }
        }
    })
}

pub struct StackRow {
    pub id: Uuid,
    pub server_id: Uuid,
    pub status: String,
    pub spec: StackSpec,
}

/// Compose project name: the service name (at most 40 characters) plus six hex
/// characters, so two environments can hold a stack with the same name.
pub fn project_name(name: &str) -> String {
    let base: String = name.chars().take(40).collect();
    let suffix = &Uuid::new_v4().simple().to_string()[..6];
    format!("{}-{suffix}", base.trim_end_matches('-'))
}

pub fn check_compose_text(text: &str) -> Result<(), ApiError> {
    if text.trim().is_empty() {
        return Err(bad("invalid", "compose file is empty"));
    }
    if text.len() > MAX_COMPOSE_BYTES || text.contains('\0') {
        return Err(bad(
            "invalid",
            "compose file must be at most 256 KiB without NUL bytes",
        ));
    }
    Ok(())
}

pub fn check_git(git: &StackGit) -> Result<(), ApiError> {
    validate_git_url(&git.repo).map_err(core_error)?;
    validate_branch(&git.branch).map_err(core_error)?;
    validate_rel_path(&git.compose_file).map_err(core_error)?;
    if git.compose_file == "."
        || !(git.compose_file.ends_with(".yml") || git.compose_file.ends_with(".yaml"))
    {
        return Err(bad("invalid", "compose file must end in .yml or .yaml"));
    }
    Ok(())
}

pub async fn load(state: &AppState, id: Uuid) -> Result<StackRow, ApiError> {
    let row = sqlx::query!(
        r#"SELECT id, server_id, kind, status, spec FROM services WHERE id = $1"#,
        id
    )
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?
    .ok_or_else(|| not_found("service not found"))?;
    if row.kind != "compose" {
        return Err(bad("invalid_kind", "this service is not a compose stack"));
    }
    let mut spec: StackSpec = serde_json::from_value(row.spec)
        .map_err(|_| bad("invalid_spec", "stored stack spec is not valid"))?;
    spec.detached_databases = sqlx::query_scalar::<_, sqlx::types::Json<DetachedComposeDatabase>>(
        "SELECT resources FROM compose_database_extractions WHERE stack_id = $1 ORDER BY component",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?
    .into_iter()
    .map(|resources| resources.0)
    .collect();
    if !spec.detached_databases.is_empty() {
        let routed = routed_services(state, id, &spec).await?;
        replan(&mut spec, &routed)?;
    }
    Ok(StackRow {
        id: row.id,
        server_id: row.server_id,
        status: row.status,
        spec,
    })
}

pub async fn save(state: &AppState, id: Uuid, spec: &StackSpec) -> Result<(), ApiError> {
    let value = serde_json::to_value(spec).map_err(|_| bad("invalid_spec", "stack spec"))?;
    sqlx::query!(
        r#"UPDATE services SET spec = spec || $2, updated_at = now() WHERE id = $1"#,
        id,
        value
    )
    .execute(&state.pool)
    .await
    .map_err(ApiError::database)?;
    Ok(())
}

/// Compose services that need the proxy network: every domain target plus the main service.
pub async fn routed_services(
    state: &AppState,
    id: Uuid,
    spec: &StackSpec,
) -> Result<Vec<String>, ApiError> {
    let mut routed: Vec<String> = sqlx::query_scalar!(
        r#"
        SELECT DISTINCT compose_service AS "service!"
        FROM domains
        WHERE service_id = $1 AND compose_service IS NOT NULL
        "#,
        id
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    if let Some(main) = &spec.main_service {
        if !routed.contains(main) {
            routed.push(main.clone());
        }
    }
    routed.sort();
    Ok(routed)
}

/// Re-run the transform. A Git stack that was never fetched has no plan yet.
pub fn replan(spec: &mut StackSpec, routed: &[String]) -> Result<(), ApiError> {
    if spec.compose_yaml.trim().is_empty() {
        spec.generated_yaml.clear();
        spec.services.clear();
        spec.containers.clear();
        spec.warnings.clear();
        return Ok(());
    }
    let routed: Vec<&str> = routed.iter().map(String::as_str).collect();
    let rewritten;
    let source = if spec.detached_databases.is_empty() {
        &spec.compose_yaml
    } else {
        rewritten = detach_compose_databases(&spec.compose_yaml, &spec.detached_databases)
            .map_err(core_error)?;
        &rewritten
    };
    let plan = transform_compose(
        &spec.project,
        source,
        &routed,
        spec.network_isolation.unwrap_or(true),
    )
    .map_err(core_error)?;
    spec.generated_yaml = plan.yaml;
    spec.warnings = plan.warnings;
    spec.containers = plan
        .services
        .iter()
        .map(|service| (service.name.clone(), service.container.clone()))
        .collect();
    spec.services = plan
        .services
        .into_iter()
        .map(|service| StackServiceSpec {
            name: service.name,
            container: service.container,
            image: service.image,
            build: service.build,
            routed: service.routed,
        })
        .collect();
    Ok(())
}

/// The compose service a new domain points at. Other kinds must not set one.
pub async fn domain_target(
    state: &AppState,
    service_id: Uuid,
    requested: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let kind = sqlx::query_scalar!(r#"SELECT kind FROM services WHERE id = $1"#, service_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?
        .ok_or_else(|| not_found("service not found"))?;
    if kind != "compose" {
        if requested.is_some() {
            return Err(bad(
                "invalid",
                "compose_service only applies to compose stacks",
            ));
        }
        return Ok(None);
    }
    let stack = load(state, service_id).await?;
    let target = requested
        .map(str::to_owned)
        .or(stack.spec.main_service.clone())
        .ok_or_else(|| {
            bad(
                "missing_compose_service",
                "choose which compose service receives this domain",
            )
        })?;
    validate_compose_service(&target).map_err(core_error)?;
    if !stack.spec.services.is_empty() && !stack.spec.containers.contains_key(&target) {
        return Err(bad(
            "invalid",
            format!("compose service '{target}' is not in this stack"),
        ));
    }
    Ok(Some(target))
}

/// After a domain change, attach the target to the proxy network and re-apply a running stack.
pub fn refresh_network_later(state: &AppState, service_id: Uuid) {
    let state = state.clone();
    tokio::spawn(async move {
        let Ok(mut stack) = load(&state, service_id).await else {
            return;
        };
        let Ok(routed) = routed_services(&state, service_id, &stack.spec).await else {
            return;
        };
        let mut before: Vec<String> = stack
            .spec
            .services
            .iter()
            .filter(|service| service.routed)
            .map(|service| service.name.clone())
            .collect();
        before.sort();
        if stack.spec.services.is_empty() || before == routed {
            return;
        }
        if let Err(error) = replan(&mut stack.spec, &routed) {
            tracing::warn!(%service_id, message = %error.public_message(), "stack replan failed");
            return;
        }
        if save(&state, service_id, &stack.spec).await.is_err() {
            return;
        }
        if stack.status == "running" {
            if let Err(error) = start_action(&state, service_id, StackAction::Up, "domain").await {
                tracing::warn!(%service_id, message = %error.public_message(), "stack refresh did not start");
            }
        }
    });
}

pub(crate) async fn load_env(
    state: &AppState,
    id: Uuid,
) -> Result<Vec<(String, String)>, ApiError> {
    let rows = sqlx::query!(
        r#"
        SELECT key, value_enc
        FROM env_vars
        WHERE service_id = $1 AND is_build_secret = FALSE
        ORDER BY key
        "#,
        id
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let bytes = state.cipher.decrypt(&row.value_enc).map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "crypto_error",
                "stored environment value could not be decrypted",
            )
        })?;
        let value = String::from_utf8(bytes)
            .map_err(|_| bad("invalid", "stored environment value is not UTF-8"))?;
        out.push((row.key, value));
    }
    Ok(out)
}

pub async fn env_keys(state: &AppState, id: Uuid) -> Result<Vec<String>, ApiError> {
    let mut keys = sqlx::query_scalar!(
        r#"SELECT key FROM env_vars WHERE service_id = $1 AND is_build_secret = FALSE ORDER BY key"#,
        id
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    for (k, _) in load_dymini_panel_image_vars(state, id).await? {
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    Ok(keys)
}

pub(crate) async fn load_dymini_panel_image_vars(
    state: &AppState,
    id: Uuid,
) -> Result<Vec<(String, String)>, ApiError> {
    let current_image: Option<String> =
        sqlx::query_scalar("SELECT current_image FROM services WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(ApiError::database)?
            .flatten();

    let recent_images: Vec<(String, String)> = sqlx::query_as::<_, (String, String)>(
        r#"
        SELECT tag, image_ref
        FROM dymini_panel_images
        WHERE service_id = $1
        ORDER BY created_at DESC
        LIMIT 50
        "#,
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;

    Ok(compose_image_env_vars(
        current_image.as_deref(),
        &recent_images,
    ))
}

fn secret_values(env: &[(String, String)]) -> Vec<String> {
    dymini_panel_core::env_secrets(env)
}

fn redact_env(text: &str, env: &[(String, String)]) -> String {
    let secrets = secret_values(env);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    redact(text, &refs)
}

/// Lock the stack, record a deployment, and run the action in the background.
pub async fn start_action(
    state: &AppState,
    id: Uuid,
    action: StackAction,
    trigger: &str,
) -> Result<DeploymentView, ApiError> {
    start_action_with_image(state, id, action, trigger, None).await
}

/// Same as [`start_action`], with an optional `image_ref` recorded on the deployment row.
pub async fn start_action_with_image(
    state: &AppState,
    id: Uuid,
    action: StackAction,
    trigger: &str,
    image_ref: Option<&str>,
) -> Result<DeploymentView, ApiError> {
    let stack = load(state, id).await?;
    crate::routes::plugins::protect_stack_action(state, id, trigger).await?;
    if stack.spec.project.is_empty() {
        return Err(conflict("not_configured", "save a compose file first"));
    }
    if !action.writes_files() && stack.spec.compose_path.is_empty() {
        return Err(conflict(
            "not_deployed",
            "start the stack before this action",
        ));
    }
    driver_for(state, stack.server_id).await?;
    let effective_image: Option<String> = match image_ref {
        Some(img) => Some(img.to_owned()),
        None => sqlx::query_scalar("SELECT current_image FROM services WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(ApiError::database)?
            .flatten(),
    };
    let local = server_kind(state, stack.server_id).await? == "local";
    let builds = matches!(
        action.compose(stack.spec.build_on_deploy),
        ComposeAction::UpBuild
    ) || (action.starts() && stack.spec.services.iter().any(|service| service.build));
    let previous = sqlx::query_scalar!(
        r#"
        WITH old AS (
            SELECT id, status FROM services WHERE id = $1 AND kind = 'compose' FOR UPDATE
        )
        UPDATE services s
        SET status = 'deploying', updated_at = now()
        FROM old
        WHERE s.id = old.id AND old.status <> 'deploying'
        RETURNING old.status
        "#,
        id
    )
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;

    let Some(previous) = previous else {
        if action.starts() {
            let queued_id = sqlx::query_scalar::<_, Uuid>(
                r#"
                INSERT INTO deployments (service_id, image_ref, status, trigger, logs)
                VALUES ($1, $2, 'queued', $3, 'queued behind running stack action\n')
                RETURNING id
                "#,
            )
            .bind(id)
            .bind(effective_image.as_deref())
            .bind(format!("{trigger}:{}", action.as_str()))
            .fetch_one(&state.pool)
            .await
            .map_err(ApiError::database)?;

            match state.stack_runs.enqueue(
                id,
                QueuedStackRun {
                    deployment_id: queued_id,
                    action,
                    local_build: local && builds,
                },
            ) {
                Ok(superseded) => {
                    if let Some(old_queued) = superseded {
                        let _ = sqlx::query(
                            r#"
                            UPDATE deployments
                            SET status = 'cancelled',
                                error = 'superseded by a newer deployment',
                                logs = logs || 'superseded by a newer deployment\n',
                                finished_at = now()
                            WHERE id = $1
                            "#,
                        )
                        .bind(old_queued.deployment_id)
                        .execute(&state.pool)
                        .await;
                    }
                    return load_deployment(state, queued_id).await;
                }
                Err(()) => {
                    // The running action just finished between the status check and enqueue;
                    // clean up the temporary queued row and fall back to conflict or retry.
                    let _ = sqlx::query("DELETE FROM deployments WHERE id = $1")
                        .bind(queued_id)
                        .execute(&state.pool)
                        .await;
                }
            }
        }
        return Err(conflict(
            "deploy_in_progress",
            "a stack action is already running",
        ));
    };

    let inserted = sqlx::query_scalar::<_, Uuid>(
        r#"
        INSERT INTO deployments (service_id, image_ref, status, trigger, logs, started_at)
        VALUES ($1, $2, 'running', $3, '', now())
        RETURNING id
        "#,
    )
    .bind(id)
    .bind(effective_image.as_deref())
    .bind(format!("{trigger}:{}", action.as_str()))
    .fetch_one(&state.pool)
    .await;
    let deployment_id = match inserted {
        Ok(deployment_id) => deployment_id,
        Err(error) => {
            // Do not leave the stack locked in `deploying`.
            let _ = sqlx::query!(
                r#"UPDATE services SET status = $2, updated_at = now() WHERE id = $1"#,
                id,
                previous
            )
            .execute(&state.pool)
            .await;
            return Err(ApiError::database(error));
        }
    };
    let (cancel, guard) = state.stack_runs.begin(id, local && builds);
    let task_state = state.clone();
    tokio::spawn(async move {
        execute(
            &task_state,
            id,
            deployment_id,
            action,
            &previous,
            cancel,
            guard,
        )
        .await;
    });
    load_deployment(state, deployment_id).await
}

/// What a push to a stack's Git branch did.
pub enum PushDeploy {
    Started(DeploymentView),
    /// Push deploys are off for this stack.
    Off,
    /// The stack builds on the panel host, which is busy; it deploys once there is room.
    Waiting,
}

/// How long a push deploy waits for the load guard before it gives up.
const PUSH_WAIT: Duration = Duration::from_secs(30 * 60);

/// A push reached the Git branch of a stack: deploy it when the stack asked for that.
/// A stack that builds on deploy rebuilds, because `build_on_deploy` turns the plain
/// deploy into `up --build`. Stacks that build wait while the load guard holds builds.
pub async fn push_deploy(state: &AppState, id: Uuid) -> Result<PushDeploy, ApiError> {
    let stack = load(state, id).await?;
    if !stack.spec.deploy_on_push || stack.spec.source != "git" {
        return Ok(PushDeploy::Off);
    }
    let builds = stack.spec.build_on_deploy || stack.spec.services.iter().any(|s| s.build);
    if builds && state.guard.hold(Duration::ZERO).is_some() {
        let task_state = state.clone();
        tokio::spawn(async move {
            if task_state.guard.wait_for_room(PUSH_WAIT).await {
                if let Err(error) = start_action(&task_state, id, StackAction::Up, "push").await {
                    tracing::warn!(stack = %id, error = %error.public_message(), "held push deploy could not start");
                }
            } else {
                crate::events::record(
                    &task_state.pool,
                    crate::events::Event::warning(
                        "stack.push_skipped",
                        "Push deploy skipped: the server stayed busy",
                    )
                    .message("The load guard held this build for 30 minutes. Deploy the stack by hand when the server has room.")
                    .service(id),
                )
                .await;
            }
        });
        return Ok(PushDeploy::Waiting);
    }
    start_action(state, id, StackAction::Up, "push")
        .await
        .map(PushDeploy::Started)
}

/// Stop the running action of a stack. The action ends as `cancelled`.
pub async fn cancel(state: &AppState, id: Uuid) -> Result<(), ApiError> {
    if state.stack_runs.cancel(id) {
        Ok(())
    } else {
        Err(conflict("not_running", "this stack has no action running"))
    }
}

/// How an action ended.
enum Ended {
    Finished,
    Failed(String),
    Cancelled,
    TimedOut(u64),
}

async fn execute(
    state: &AppState,
    id: Uuid,
    mut deployment_id: Uuid,
    mut action: StackAction,
    previous: &str,
    mut cancel: CancellationToken,
    guard: RunGuard,
) {
    let mut previous = previous.to_owned();
    loop {
        let log = LiveLog::default();
        let flusher = spawn_flusher(state, deployment_id, &log);
        let limit = state.config.stack_timeout_secs;
        let ended = {
            let work = run(state, id, action, &log);
            tokio::pin!(work);
            let timeout = async {
                if limit == 0 {
                    std::future::pending::<()>().await;
                } else {
                    tokio::time::sleep(Duration::from_secs(limit)).await;
                }
            };
            // Dropping `work` at the end of this block stops the docker compose process.
            tokio::select! {
                result = &mut work => match result {
                    Ok(()) => Ended::Finished,
                    Err(message) => Ended::Failed(message),
                },
                () = cancel.cancelled() => Ended::Cancelled,
                () = timeout => Ended::TimedOut(limit),
            }
        };
        flusher.abort();
        let stop_reason = state.stack_runs.reason(id);
        let (status, error, service_status) = match &ended {
            Ended::Finished => (
                "succeeded",
                None,
                match action {
                    StackAction::Down => "stopped",
                    StackAction::Pull => previous.as_str(),
                    _ => "running",
                },
            ),
            Ended::Failed(message) => (
                "failed",
                Some(message.clone()),
                if action.starts() {
                    "failed"
                } else {
                    previous.as_str()
                },
            ),
            Ended::TimedOut(secs) => (
                "failed",
                Some(format!(
                    "stopped after {} minutes; raise DYMINI_PANEL_STACK_TIMEOUT_SECS for slower builds",
                    secs.div_ceil(60)
                )),
                if action.starts() {
                    "failed"
                } else {
                    previous.as_str()
                },
            ),
            Ended::Cancelled => (
                "cancelled",
                Some(stop_reason.unwrap_or_else(|| "cancelled".to_owned())),
                // The old containers keep running when the build never got that far.
                if !action.starts() {
                    previous.as_str()
                } else if previous == "running" {
                    "running"
                } else {
                    "stopped"
                },
            ),
        };
        if let Some(message) = &error {
            log.push(&format!("{message}\n"));
        }
        let logs = log.snapshot();

        if matches!(ended, Ended::Cancelled) {
            if let Some(queued) = state.stack_runs.take_queued(id) {
                let _ = sqlx::query(
                    r#"
                    UPDATE deployments
                    SET status = 'cancelled',
                        error = 'cancelled',
                        logs = logs || 'cancelled\n',
                        finished_at = now()
                    WHERE id = $1
                    "#,
                )
                .bind(queued.deployment_id)
                .execute(&state.pool)
                .await;
            }
        } else if let Some((next, next_cancel)) = state.stack_runs.advance(id) {
            let promoted = async {
                let mut tx = state.pool.begin().await?;
                sqlx::query(
                    r#"
                    UPDATE deployments
                    SET status = $2, error = $3, logs = $4, finished_at = now()
                    WHERE id = $1
                    "#,
                )
                .bind(deployment_id)
                .bind(status)
                .bind(&error)
                .bind(&logs)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    r#"
                    UPDATE deployments
                    SET status = 'running', logs = '', started_at = now()
                    WHERE id = $1
                    "#,
                )
                .bind(next.deployment_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await
            }
            .await;
            if let Err(save_error) = promoted {
                tracing::error!(%save_error, "could not promote queued stack deployment");
            }
            let event = match &ended {
                Ended::Finished => crate::events::Event::info(
                    &format!("stack.{}", action.as_str()),
                    format!("Stack {} finished", action.as_str()),
                ),
                Ended::Cancelled => crate::events::Event::warning(
                    "stack.cancelled",
                    format!("Stack {} was cancelled", action.as_str()),
                ),
                Ended::Failed(_) | Ended::TimedOut(_) => crate::events::Event::warning(
                    "stack.failed",
                    format!("Stack {} failed", action.as_str()),
                )
                .message(error.clone().unwrap_or_default()),
            };
            crate::events::record(&state.pool, event.service(id)).await;
            previous = service_status.to_owned();
            deployment_id = next.deployment_id;
            action = next.action;
            cancel = next_cancel;
            continue;
        }

        // The action is over and nothing is queued: a Cancel from here on is answered "not
        // running". The service stays `deploying` until the final status below, so no new
        // action can start in between.
        drop(guard);
        // One commit, so a reader that sees the deployment finished also sees the
        // stack leave `deploying`. Two separate updates let a poll observe
        // `cancelled` while the service is still `deploying`, and the next action
        // is then refused.
        let saved = async {
            let mut tx = state.pool.begin().await?;
            sqlx::query!(
                r#"
        UPDATE deployments
        SET status = $2, error = $3, logs = $4, finished_at = now()
        WHERE id = $1
        "#,
                deployment_id,
                status,
                error,
                logs
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query!(
                r#"UPDATE services SET status = $2, updated_at = now() WHERE id = $1"#,
                id,
                service_status
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await
        }
        .await;
        if let Err(save_error) = saved {
            tracing::error!(%save_error, "could not finish the stack deployment");
        }
        let event = match &ended {
            Ended::Finished => crate::events::Event::info(
                &format!("stack.{}", action.as_str()),
                format!("Stack {} finished", action.as_str()),
            ),
            Ended::Cancelled => crate::events::Event::warning(
                "stack.cancelled",
                format!("Stack {} was cancelled", action.as_str()),
            ),
            Ended::Failed(_) | Ended::TimedOut(_) => crate::events::Event::warning(
                "stack.failed",
                format!("Stack {} failed", action.as_str()),
            )
            .message(error.clone().unwrap_or_default()),
        };
        crate::events::record(&state.pool, event.service(id)).await;
        break;
    }
}

/// Registry logins for the images a stack pulls. Images from a registry without a
/// saved login are left to the node's own `docker login`.
async fn registry_logins(state: &AppState, spec: &StackSpec) -> Vec<RegistryAuth> {
    let mut logins: Vec<RegistryAuth> = Vec::new();
    for image in spec
        .services
        .iter()
        .filter_map(|service| service.image.as_deref())
    {
        match crate::deploy::registry_auth(state, image, None).await {
            Ok(Some(login)) if !logins.iter().any(|known| known.server == login.server) => {
                logins.push(login);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(image, message = %error.public_message(), "registry login skipped");
            }
        }
    }
    logins
}

/// The registries named by an authentication failure, to tell the user where to add a login.
fn registry_hint(message: &str, spec: &StackSpec) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    let denied = [
        "unauthorized",
        "denied",
        "authentication required",
        "no basic auth credentials",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if !denied {
        return None;
    }
    let mut hosts: Vec<&str> = spec
        .services
        .iter()
        .filter_map(|service| service.image.as_deref())
        .map(dymini_panel_core::image_registry)
        .collect();
    hosts.sort_unstable();
    hosts.dedup();
    Some(format!(
        "The registry refused the request. If an image is private, save a login for its registry (this stack uses {}) under Registries; stacks use those logins when they pull.",
        hosts.join(", ")
    ))
}

async fn run(state: &AppState, id: Uuid, action: StackAction, log: &LiveLog) -> Result<(), String> {
    let mut stack = load(state, id)
        .await
        .map_err(|error| error.public_message())?;
    let mut env = load_env(state, id)
        .await
        .map_err(|error| error.public_message())?;
    let mut secrets: Vec<String> = secret_values(&env);
    log.set_secrets(secrets.clone());
    if let Ok(image_vars) = load_dymini_panel_image_vars(state, id).await {
        for (key, value) in image_vars {
            if !env.iter().any(|(existing, _)| existing == &key) {
                env.push((key, value));
            }
        }
    }
    let driver = driver_for(state, stack.server_id)
        .await
        .map_err(|error| error.public_message())?;
    if action.writes_files() {
        write_files(state, &mut stack, driver.as_ref(), &env, log).await?;
    } else if !stack.spec.detached_databases.is_empty() {
        write_detached_compose(driver.as_ref(), &stack.spec)
            .await
            .map_err(|error| error.public_message())?;
    }
    let logins = if action.pulls() {
        registry_logins(state, &stack.spec).await
    } else {
        Vec::new()
    };
    secrets.extend(logins.iter().map(|login| login.password.clone()));
    log.set_secrets(secrets.clone());
    let mut compose = action.compose(stack.spec.build_on_deploy);
    if !stack.spec.detached_databases.is_empty() {
        compose = compose.keep_orphans();
    }
    let (force_recreate, target_services) = if action == StackAction::ApplyEnv {
        let targets: Vec<String> = stack
            .spec
            .main_service
            .as_deref()
            .filter(|name| stack.spec.services.iter().any(|s| s.name == *name))
            .map(|name| vec![name.to_owned()])
            .unwrap_or_default();
        if !targets.is_empty() {
            log.push(&format!(
                "applying updated .env by recreating only '{}' (databases and other services stay untouched)\n",
                targets.join(", ")
            ));
        } else {
            log.push("applying updated .env by force-recreating stack services\n");
        }
        (true, targets)
    } else {
        (false, Vec::new())
    };
    let options = ComposeOptions {
        logins,
        force_recreate,
        services: target_services.clone(),
    };
    let extra_label = if force_recreate {
        if target_services.is_empty() {
            " --force-recreate".to_owned()
        } else {
            format!(" --force-recreate --no-deps {}", target_services.join(" "))
        }
    } else {
        String::new()
    };
    log.push(&format!(
        "$ docker compose {}{extra_label}\n",
        compose_label(compose)
    ));
    let sink: LogSink = {
        let log = log.clone();
        Arc::new(move |text: &str| log.push(text))
    };
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let output = driver
        .compose_run(
            &stack.spec.project,
            &stack.spec.compose_path,
            compose,
            &options,
            Some(&sink),
        )
        .await;
    match output {
        Ok(_) => Ok(()),
        Err(error) => {
            let mut message = redact(&error.to_string(), &secret_refs);
            if let Some(hint) = registry_hint(&message, &stack.spec) {
                message.push('\n');
                message.push_str(&hint);
            }
            Err(message)
        }
    }
}

fn compose_label(action: ComposeAction) -> &'static str {
    match action {
        ComposeAction::Up | ComposeAction::UpKeepOrphans => "up -d",
        ComposeAction::UpBuild | ComposeAction::UpBuildKeepOrphans => "up -d --build",
        ComposeAction::UpPull | ComposeAction::UpPullKeepOrphans => "up -d --pull always",
        ComposeAction::Down | ComposeAction::DownKeepOrphans => "down",
        ComposeAction::Restart => "restart",
        ComposeAction::Pull => "pull",
        ComposeAction::Destroy | ComposeAction::DestroyKeepOrphans => "down --volumes",
    }
}

/// Fetch the Git stack's repository on the panel host, read its compose file into the spec and
/// plan it again. Returns the directory, relative to the node data directory, the files go in.
async fn sync_compose(
    state: &AppState,
    stack: &mut StackRow,
    logs: Option<&LiveLog>,
) -> Result<String, String> {
    let project = stack.spec.project.clone();
    let git = stack
        .spec
        .git
        .clone()
        .ok_or_else(|| "git source is not configured".to_string())?;
    let checkout = format!("stacks/{project}/src");
    let dest = state.config.data_dir.join(&checkout);
    if let Some(logs) = logs {
        logs.push(&format!("syncing {} ({})\n", git.repo, git.branch));
    }
    let output = crate::build_queue::sync_repo(
        state,
        stack.id,
        git.provider_id,
        &git.repo,
        &git.branch,
        &dest,
    )
    .await?;
    if let Some(logs) = logs {
        logs.push(&output);
    }
    let (text, parent) = read_checkout_compose(&dest, &git.compose_file)?;
    check_compose_text(&text).map_err(|error| error.public_message())?;
    stack.spec.compose_yaml = text;
    let routed = routed_services(state, stack.id, &stack.spec)
        .await
        .map_err(|error| error.public_message())?;
    replan(&mut stack.spec, &routed).map_err(|error| error.public_message())?;
    Ok(if parent.is_empty() {
        checkout
    } else {
        format!("{checkout}/{parent}")
    })
}

/// Read `compose_file` from the checkout at `dest` and return its text and its folder,
/// relative to the checkout with symlinks resolved. Symlinks committed in the repository may
/// not lead outside the checkout, and the files Dymini Panel writes beside the compose file may not
/// be symlinks, so neither the read nor the later writes leave the checkout.
fn read_checkout_compose(dest: &Path, compose_file: &str) -> Result<(String, String), String> {
    let missing = || format!("{compose_file} was not found in the repository");
    let outside = || format!("{compose_file} points outside the repository");
    let root = dest.canonicalize().map_err(|_| missing())?;
    let joined = root.join(compose_file);
    let file = joined.canonicalize().map_err(|_| missing())?;
    if !file.starts_with(&root) {
        return Err(outside());
    }
    if !file.is_file() {
        return Err(format!("{compose_file} is not a file in the repository"));
    }
    let folder = joined
        .parent()
        .unwrap_or(&root)
        .canonicalize()
        .map_err(|_| missing())?;
    if !folder.starts_with(&root) {
        return Err(outside());
    }
    for name in [COMPOSE_FILE, ".env"] {
        if let Ok(meta) = std::fs::symlink_metadata(folder.join(name)) {
            if !meta.file_type().is_file() {
                return Err(format!(
                    "the repository has {name} beside {compose_file} that is not a regular file"
                ));
            }
        }
    }
    let parent = folder
        .strip_prefix(&root)
        .map_err(|_| outside())?
        .to_str()
        .ok_or_else(|| format!("{compose_file} is in a folder that is not UTF-8"))?
        .to_owned();
    let text = std::fs::read_to_string(&file).map_err(|_| missing())?;
    Ok((text, parent))
}

/// Copy the tracked files of a panel-side checkout to a remote node's data directory.
/// `.git` stays on the panel, so credentials in the Git config are not sent.
async fn ship_checkout(
    state: &AppState,
    relative: &str,
    driver: &dyn NodeDriver,
    logs: &LiveLog,
) -> Result<(), String> {
    let src = state.config.data_dir.join(relative);
    let files = dymini_panel_node::tree::git_tracked(&src).map_err(|error| error.to_string())?;
    logs.push(&format!(
        "copying {} repository files to the server\n",
        files.len()
    ));
    let bytes =
        dymini_panel_node::tree::pack_files(&src, &files).map_err(|error| error.to_string())?;
    let stream: dymini_panel_core::ByteStream = Box::pin(futures_util::stream::iter(
        std::iter::once(Ok(bytes::Bytes::from(bytes))),
    ));
    driver
        .extract_tree(relative, stream)
        .await
        .map_err(|error| error.to_string())?;
    logs.push("repository copied\n");
    Ok(())
}

/// Read the compose file from Git now, so the variables it needs, the generated file and its
/// warnings are known before the first deploy. Nothing is written to the server.
pub async fn refresh_from_git(state: &AppState, id: Uuid) -> Result<(), ApiError> {
    let mut stack = load(state, id).await?;
    if stack.status == "deploying" {
        return Err(conflict(
            "deploy_in_progress",
            "wait for the running stack action",
        ));
    }
    if stack.spec.source != "git" {
        return Err(bad(
            "invalid",
            "only a stack with a Git source can be refreshed",
        ));
    }
    if stack.spec.project.is_empty() {
        let name = crate::routes::catalog::load_service_view(state, id)
            .await?
            .name;
        stack.spec.project = project_name(&name);
    }
    validate_source(&stack.spec)?;
    sync_compose(state, &mut stack, None)
        .await
        .map_err(|message| bad("git_refresh_failed", message))?;
    save(state, id, &stack.spec).await
}

async fn write_files(
    state: &AppState,
    stack: &mut StackRow,
    driver: &dyn NodeDriver,
    env: &[(String, String)],
    logs: &LiveLog,
) -> Result<(), String> {
    let project = stack.spec.project.clone();
    let dir = if stack.spec.source == "git" {
        let synced = sync_compose(state, stack, Some(logs)).await?;
        let remote = server_kind(state, stack.server_id)
            .await
            .map_err(|error| error.public_message())?
            != "local";
        if remote {
            ship_checkout(state, &format!("stacks/{project}/src"), driver, logs).await?;
        }
        synced
    } else {
        format!("stacks/{project}")
    };
    if stack.spec.generated_yaml.is_empty() {
        return Err("the stack has no compose file".into());
    }
    let env_file = render_env_file(env).map_err(|error| error.to_string())?;
    let compose_path = format!("{dir}/{COMPOSE_FILE}");
    driver
        .write_file(&compose_path, stack.spec.generated_yaml.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    driver
        .write_file(&format!("{dir}/.env"), env_file.as_bytes())
        .await
        .map_err(|error| error.to_string())?;
    stack.spec.compose_path = compose_path;
    save(state, stack.id, &stack.spec)
        .await
        .map_err(|error| error.public_message())?;
    for warning in &stack.spec.warnings {
        logs.push(&format!("warning: {warning}\n"));
    }
    let mut env_keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    env_keys.sort_unstable();
    let keys_summary = if env_keys.is_empty() {
        String::new()
    } else if env_keys.len() > 20 {
        format!(
            ": {}, ... (+{} more)",
            env_keys[..20].join(", "),
            env_keys.len() - 20
        )
    } else {
        format!(": {}", env_keys.join(", "))
    };
    logs.push(&format!(
        "wrote {} and .env ({} variables{keys_summary})\n",
        stack.spec.compose_path,
        env.len()
    ));
    Ok(())
}

// Logs of one compose service, with environment values masked.
pub async fn service_logs(
    state: &AppState,
    id: Uuid,
    service: &str,
    tail: u32,
) -> Result<String, ApiError> {
    let stack = load(state, id).await?;
    let container = stack
        .spec
        .containers
        .get(service)
        .ok_or_else(|| not_found("that compose service is not in this stack"))?;
    let driver = driver_for(state, stack.server_id).await?;
    let logs = driver
        .container_logs(container, tail.min(5000))
        .await
        .map_err(core_error)?;
    let env = load_env(state, id).await?;
    Ok(redact_env(&logs, &env))
}

/// Logs of one compose service, or of all of them when `service` is `None`.
/// The combined form tails each service (100 lines by default) under a header.
pub async fn logs_view(
    state: &AppState,
    id: Uuid,
    service: Option<String>,
    tail: Option<u32>,
) -> Result<crate::routes::stacks::StackLogsView, ApiError> {
    let stack = load(state, id).await?;
    let services: Vec<String> = stack.spec.containers.keys().cloned().collect();
    let logs = match &service {
        Some(name) => service_logs(state, id, name, tail.unwrap_or(200)).await?,
        None => {
            let mut out = String::new();
            for name in &services {
                out.push_str(&format!("==> {name} <==\n"));
                match service_logs(state, id, name, tail.unwrap_or(100)).await {
                    Ok(logs) => out.push_str(&logs),
                    Err(err) => out.push_str(&format!("(no logs: {})\n", err.public_message())),
                }
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            out
        }
    };
    Ok(crate::routes::stacks::StackLogsView {
        service,
        services,
        logs,
    })
}

/// Whether each compose service's container is running. `None` when the node is unreachable.
pub async fn running_states(state: &AppState, stack: &StackRow) -> Vec<Option<bool>> {
    let Ok(driver) = driver_for(state, stack.server_id).await else {
        return vec![None; stack.spec.services.len()];
    };
    let mut out = Vec::with_capacity(stack.spec.services.len());
    for service in &stack.spec.services {
        out.push(Some(
            driver
                .container_running(&service.container)
                .await
                .unwrap_or(false),
        ));
    }
    out
}

/// Stop the project, optionally drop its named volumes, blank the `.env`, and delete the row.
pub async fn destroy(state: &AppState, id: Uuid, volumes: bool) -> Result<(), ApiError> {
    let mut tx = state.pool.begin().await.map_err(ApiError::database)?;
    // Serialize removal with extraction and the deployment claim on this row.
    sqlx::query("SELECT id FROM services WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(ApiError::database)?
        .ok_or_else(|| not_found("service not found"))?;
    let stack = load(state, id).await?;
    if stack.status == "deploying" {
        return Err(conflict("deploy_in_progress", "a stack action is running"));
    }
    if !stack.spec.compose_path.is_empty() {
        let driver = driver_for(state, stack.server_id).await?;
        let mut action = if volumes {
            ComposeAction::Destroy
        } else {
            ComposeAction::Down
        };
        if !stack.spec.detached_databases.is_empty() {
            write_detached_compose(driver.as_ref(), &stack.spec).await?;
            action = action.keep_orphans();
        }
        let env = load_env(state, id).await?;
        driver
            .compose(&stack.spec.project, &stack.spec.compose_path, action)
            .await
            .map_err(|error| {
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "node",
                    redact_env(&error.to_string(), &env),
                )
            })?;
        if let Some((dir, _)) = stack.spec.compose_path.rsplit_once('/') {
            let _ = driver.write_file(&format!("{dir}/.env"), b"").await;
        }
    }
    sqlx::query!(r#"DELETE FROM services WHERE id = $1"#, id)
        .execute(&mut *tx)
        .await
        .map_err(ApiError::database)?;
    tx.commit().await.map_err(ApiError::database)?;
    Ok(())
}

async fn write_detached_compose(driver: &dyn NodeDriver, spec: &StackSpec) -> Result<(), ApiError> {
    if spec.generated_yaml.is_empty() {
        return Err(conflict(
            "compose_plan_unavailable",
            "The stack needs its current Compose file before this action.",
        ));
    }
    driver
        .write_file(&spec.compose_path, spec.generated_yaml.as_bytes())
        .await
        .map_err(|_| {
            conflict(
                "compose_write_failed",
                "Could not write the protected Compose file.",
            )
        })
}

/// A compose project name chosen by the user. It is the prefix of the stack's containers,
/// networks and named volumes, so using the name of a project that already runs on the server
/// (or whose volumes are still there) takes those volumes over. Names are unique per server.
pub async fn claim_project(
    state: &AppState,
    server_id: Uuid,
    except: Option<Uuid>,
    name: &str,
) -> Result<String, ApiError> {
    let name = name.trim();
    validate_name(name).map_err(core_error)?;
    let taken = sqlx::query_scalar!(
        r#"
        SELECT id
        FROM services
        WHERE kind = 'compose'
          AND server_id = $1
          AND spec ->> 'project' = $2
          AND ($3::uuid IS NULL OR id <> $3)
        LIMIT 1
        "#,
        server_id,
        name,
        except
    )
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    if taken.is_some() {
        return Err(conflict(
            "project_taken",
            "another stack on this server already uses that project name",
        ));
    }
    Ok(name.to_owned())
}

/// Fields a new stack row starts with.
pub fn initial_spec(
    name: &str,
    source: &str,
    compose_yaml: String,
    git: Option<StackGit>,
    main_service: Option<String>,
    template: Option<String>,
) -> Result<StackSpec, ApiError> {
    let mut spec = StackSpec {
        project: project_name(name),
        source: source.to_owned(),
        compose_yaml,
        git,
        template,
        main_service,
        ..StackSpec::default()
    };
    validate_source(&spec)?;
    let routed: Vec<String> = spec.main_service.iter().cloned().collect();
    replan(&mut spec, &routed)?;
    Ok(spec)
}

pub fn validate_source(spec: &StackSpec) -> Result<(), ApiError> {
    if let Some(main) = &spec.main_service {
        validate_compose_service(main).map_err(core_error)?;
    }
    match spec.source.as_str() {
        "inline" => check_compose_text(&spec.compose_yaml),
        "git" => {
            let git = spec
                .git
                .as_ref()
                .ok_or_else(|| bad("invalid", "git source needs a repository"))?;
            check_git(git)
        }
        _ => Err(bad("invalid", "source must be inline or git")),
    }
}

pub fn spec_json(spec: &StackSpec) -> Value {
    serde_json::to_value(spec).unwrap_or_else(|_| json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_names_are_valid_and_unique() {
        let long = "a".repeat(63);
        let first = project_name(&long);
        assert_eq!(first.len(), 47);
        validate_name(&first).unwrap();
        assert_ne!(first, project_name(&long));
        assert!(project_name("web-").starts_with("web-"));
    }

    #[test]
    fn replan_fills_containers_and_clears_unfetched_git() {
        let mut spec = initial_spec(
            "blog",
            "inline",
            "services:\n  web:\n    image: nginx\n  db:\n    image: postgres\n".into(),
            None,
            Some("web".into()),
            None,
        )
        .unwrap();
        assert_eq!(spec.containers["web"], format!("{}-web-1", spec.project));
        assert!(spec.services.iter().any(|s| s.name == "web" && s.routed));
        assert!(spec.services.iter().any(|s| s.name == "db" && !s.routed));
        spec.compose_yaml.clear();
        replan(&mut spec, &[]).unwrap();
        assert!(spec.generated_yaml.is_empty() && spec.containers.is_empty());
    }

    #[test]
    fn rejects_bad_sources() {
        let missing = initial_spec(
            "blog",
            "inline",
            "services:\n  web:\n    image: nginx\n".into(),
            None,
            Some("api".into()),
            None,
        );
        assert!(missing.is_err());
        assert!(initial_spec("blog", "inline", " ".into(), None, None, None).is_err());
        assert!(initial_spec("blog", "ftp", "x".into(), None, None, None).is_err());
        let git = StackGit {
            provider_id: Uuid::nil(),
            repo: "https://github.com/acme/app".into(),
            branch: "main".into(),
            compose_file: "deploy/compose.yml".into(),
        };
        assert!(initial_spec("blog", "git", String::new(), Some(git.clone()), None, None).is_ok());
        for file in ["../compose.yml", "/etc/compose.yml", "compose.txt", "."] {
            let bad = StackGit {
                compose_file: file.into(),
                ..git.clone()
            };
            assert!(check_git(&bad).is_err(), "{file}");
        }
        assert!(check_git(&StackGit {
            branch: "-x".into(),
            ..git
        })
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn checkout_compose_stays_inside_the_checkout() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("dymini-panel-compose-{}", Uuid::new_v4()));
        let repo = base.join("src");
        let outside = base.join("outside");
        std::fs::create_dir_all(repo.join("deploy")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let yaml = "services:\n  web:\n    image: nginx\n";
        std::fs::write(outside.join("secret.yml"), yaml).unwrap();
        std::fs::write(repo.join("deploy/compose.yml"), yaml).unwrap();

        let (text, parent) = read_checkout_compose(&repo, "deploy/compose.yml").unwrap();
        assert_eq!((text.as_str(), parent.as_str()), (yaml, "deploy"));
        assert_eq!(
            read_checkout_compose(&repo, "deploy/compose.yml")
                .unwrap()
                .0,
            yaml
        );

        symlink("deploy/compose.yml", repo.join("docker-compose.yml")).unwrap();
        assert_eq!(
            read_checkout_compose(&repo, "docker-compose.yml")
                .unwrap()
                .1,
            ""
        );
        symlink("deploy", repo.join("alias")).unwrap();
        assert_eq!(
            read_checkout_compose(&repo, "alias/compose.yml").unwrap().1,
            "deploy"
        );

        symlink(outside.join("secret.yml"), repo.join("leak.yml")).unwrap();
        assert!(read_checkout_compose(&repo, "leak.yml").is_err());
        symlink(&outside, repo.join("out")).unwrap();
        assert!(read_checkout_compose(&repo, "out/secret.yml").is_err());
        std::fs::create_dir_all(repo.join("dir.yml")).unwrap();
        assert!(read_checkout_compose(&repo, "dir.yml").is_err());
        assert!(read_checkout_compose(&repo, "absent.yml").is_err());

        symlink(outside.join("env"), repo.join("deploy/.env")).unwrap();
        assert!(read_checkout_compose(&repo, "deploy/compose.yml").is_err());
        std::fs::remove_file(repo.join("deploy/.env")).unwrap();
        symlink(
            outside.join("c.yml"),
            repo.join("deploy").join(COMPOSE_FILE),
        )
        .unwrap();
        assert!(read_checkout_compose(&repo, "deploy/compose.yml").is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stack_runs_coalesce_and_advance_queued_deploys() {
        let runs = Arc::new(StackRuns::default());
        let stack_id = Uuid::new_v4();
        let dep1 = Uuid::new_v4();
        let dep2 = Uuid::new_v4();

        // Cannot enqueue when nothing is running.
        assert!(runs
            .enqueue(
                stack_id,
                QueuedStackRun {
                    deployment_id: dep1,
                    action: StackAction::Up,
                    local_build: false,
                }
            )
            .is_err());

        let (_token, guard) = runs.begin(stack_id, false);
        assert_eq!(runs.counts(), (1, 0));

        // First queued deploy has no predecessor.
        let prev = runs
            .enqueue(
                stack_id,
                QueuedStackRun {
                    deployment_id: dep1,
                    action: StackAction::Up,
                    local_build: false,
                },
            )
            .unwrap();
        assert!(prev.is_none());

        // Second queued deploy supersedes the first.
        let prev = runs
            .enqueue(
                stack_id,
                QueuedStackRun {
                    deployment_id: dep2,
                    action: StackAction::Rebuild,
                    local_build: true,
                },
            )
            .unwrap();
        assert_eq!(prev.unwrap().deployment_id, dep1);

        // Advancing promotes the latest queued deploy and updates local_build.
        let (promoted, next_token) = runs.advance(stack_id).unwrap();
        assert_eq!(promoted.deployment_id, dep2);
        assert_eq!(promoted.action, StackAction::Rebuild);
        assert!(!next_token.is_cancelled());
        assert_eq!(runs.counts(), (1, 1));
        assert!(runs.advance(stack_id).is_none());

        drop(guard);
        assert_eq!(runs.counts(), (0, 0));
    }
}
