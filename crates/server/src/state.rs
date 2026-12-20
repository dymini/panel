use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, RwLock};

use governor::clock::DefaultClock;
use governor::middleware::NoOpMiddleware;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{Quota, RateLimiter};
use sqlx::PgPool;
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

use crate::agent::AgentRegistry;
use crate::driver::LocalDriver;
use crate::logs::LogHub;
use crate::Config;
use dymini_panel_core::Cipher;

/// Per-server backup concurrency limit and its semaphore.
pub type BackupSlots = Mutex<HashMap<Uuid, (usize, Arc<Semaphore>)>>;

pub type LoginLimiter =
    RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock, NoOpMiddleware>;

/// Shared handle for HTTP handlers and background jobs.
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<Config>,
    pub cipher: Arc<Cipher>,
    pub login_limiter: Arc<LoginLimiter>,
    /// Registration and token-endpoint requests, per client IP.
    pub oauth_limiter: Arc<LoginLimiter>,
    /// MCP JSON-RPC requests, per client IP.
    pub mcp_limiter: Arc<LoginLimiter>,
    pub local_driver: Arc<LocalDriver>,
    pub agents: Arc<AgentRegistry>,
    pub backup_slots: Arc<BackupSlots>,
    pub logs: Arc<LogHub>,
    pub updates: Arc<crate::update::Updates>,
    /// Running compose stack actions, so one can be cancelled.
    pub stack_runs: Arc<crate::stacks::StackRuns>,
    /// Host load, and whether new builds may start.
    pub guard: Arc<crate::guard::LoadGuard>,
    /// Rate-limit buckets and counters for the edge gate.
    pub edge: Arc<crate::gate::EdgeMemory>,
    /// Cached Cloudflare Access settings and signing keys.
    pub cloudflare: Arc<crate::cloudflare::Runtime>,
    pub(crate) tunnel_proxy: Arc<crate::tunnel_proxy::TunnelProxy>,
    /// Recently verified sessions and tokens, which skip the anonymous slots.
    pub credentials: Arc<crate::shed::Known>,
    /// The `servers.id` representing this running primary panel process.
    self_node_id: Arc<RwLock<Option<Uuid>>>,
    /// True while this primary process holds the PostgreSQL cluster leader advisory lock.
    pub cluster_leader: Arc<AtomicBool>,
    /// Last `panel_settings.cluster_route_version` reconciled locally by this process.
    pub cluster_route_version: Arc<AtomicI64>,
}

impl AppState {
    pub fn new(pool: PgPool, config: Config) -> Self {
        let cipher = Arc::new(Cipher::new(*config.master_key()));
        let per_minute = NonZeroU32::new(10).expect("login quota");
        let login_limiter = Arc::new(RateLimiter::keyed(Quota::per_minute(per_minute)));
        let oauth_per_minute = NonZeroU32::new(30).expect("oauth quota");
        let oauth_limiter = Arc::new(RateLimiter::keyed(Quota::per_minute(oauth_per_minute)));
        let mcp_per_minute = NonZeroU32::new(300).expect("mcp quota");
        let mcp_limiter = Arc::new(RateLimiter::keyed(Quota::per_minute(mcp_per_minute)));
        let local_driver = Arc::new(
            LocalDriver::connect(&config.data_dir, config.docker_socket.as_deref())
                .with_cache_admin(&config.cache_admin_url)
                .with_host_proc(&config.host_proc),
        );
        let initial_node_id = config.node_id;
        Self {
            pool,
            config: Arc::new(config),
            cipher,
            login_limiter,
            oauth_limiter,
            mcp_limiter,
            local_driver,
            agents: Arc::new(AgentRegistry::default()),
            backup_slots: Arc::new(Mutex::new(HashMap::new())),
            logs: Arc::new(LogHub::default()),
            updates: Arc::default(),
            stack_runs: Arc::default(),
            guard: Arc::default(),
            edge: crate::gate::memory(),
            cloudflare: Arc::default(),
            tunnel_proxy: Arc::default(),
            credentials: Arc::default(),
            self_node_id: Arc::new(RwLock::new(initial_node_id)),
            cluster_leader: Arc::new(AtomicBool::new(true)),
            cluster_route_version: Arc::new(AtomicI64::new(0)),
        }
    }

    /// Record the resolved `servers.id` for this panel process.
    pub fn set_self_server_id(&self, id: Uuid) {
        if let Ok(mut guard) = self.self_node_id.write() {
            *guard = Some(id);
        }
    }

    /// Cached `servers.id` for this panel process if already resolved.
    pub fn cached_self_server_id(&self) -> Option<Uuid> {
        self.self_node_id.read().ok().and_then(|guard| *guard)
    }

    /// Resolve and cache the `servers.id` representing this running primary node.
    pub async fn self_server_id(&self) -> Result<Option<Uuid>, sqlx::Error> {
        if let Some(id) = self.cached_self_server_id() {
            return Ok(Some(id));
        }
        let id = if let Some(configured) = self.config.node_id {
            sqlx::query_scalar(
                "SELECT id FROM servers WHERE id = $1 AND kind IN ('local', 'primary')",
            )
            .bind(configured)
            .fetch_optional(&self.pool)
            .await?
        } else {
            sqlx::query_scalar("SELECT id FROM servers WHERE kind = 'local' LIMIT 1")
                .fetch_optional(&self.pool)
                .await?
        };
        if let Some(id) = id {
            self.set_self_server_id(id);
        }
        Ok(id)
    }

    /// Whether this primary process currently holds cluster leadership for singleton schedules.
    pub fn is_cluster_leader(&self) -> bool {
        self.cluster_leader.load(Ordering::Relaxed)
    }
}
