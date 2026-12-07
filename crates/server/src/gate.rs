//! In-memory rate limits, cached gate secret, and counters for the edge gate.
//!
//! Traefik and Cloudflare Tunnel ask the panel on gated requests. Decisions,
//! rules, and the gate secret stay in memory so requests do not wait on a
//! database round-trip. A background task flushes counts and sampled block
//! records into Postgres in batches.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use dymini_panel_core::{decide_rate, Bucket, RateKey, RateRequest, RateRule};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

const MAX_BUCKETS: usize = 65_536;
const MAX_PENDING_BLOCKS: usize = 4_096;

pub struct BlockRecord {
    pub rule_id: Uuid,
    pub host: String,
    pub path: String,
    pub ip: String,
}

pub struct EdgeMemory {
    rules: RwLock<Arc<Vec<RateRule>>>,
    buckets: std::sync::Mutex<HashMap<String, Bucket>>,
    allowed: std::sync::Mutex<HashMap<Uuid, u64>>,
    blocked: std::sync::Mutex<HashMap<Uuid, u64>>,
    pending_blocks: std::sync::Mutex<Vec<BlockRecord>>,
    gate_secret: RwLock<Option<String>>,
    loaded: Mutex<Option<Instant>>,
    pub http_requests: AtomicU64,
    pub ip_requests: AtomicU64,
}

impl Default for EdgeMemory {
    fn default() -> Self {
        Self {
            rules: RwLock::new(Arc::new(Vec::new())),
            buckets: std::sync::Mutex::new(HashMap::new()),
            allowed: std::sync::Mutex::new(HashMap::new()),
            blocked: std::sync::Mutex::new(HashMap::new()),
            pending_blocks: std::sync::Mutex::new(Vec::new()),
            gate_secret: RwLock::new(None),
            loaded: Mutex::new(None),
            http_requests: AtomicU64::new(0),
            ip_requests: AtomicU64::new(0),
        }
    }
}

impl EdgeMemory {
    pub fn cached_gate_secret(&self) -> Option<String> {
        self.gate_secret.read().ok().and_then(|guard| guard.clone())
    }

    pub fn store_gate_secret(&self, secret: String) {
        if let Ok(mut guard) = self.gate_secret.write() {
            *guard = Some(secret);
        }
    }

    pub fn has_header_rules(&self) -> bool {
        self.rules
            .read()
            .ok()
            .is_some_and(|rules| rules.iter().any(|r| r.key == RateKey::Header))
    }

    /// Queue a block event for asynchronous batched insertion during `flush`,
    /// preventing rate-limit floods from causing synchronous DB insert storms.
    pub fn record_block(&self, rule_id: Uuid, host: String, path: String, ip: String) {
        if let Ok(mut queue) = self.pending_blocks.lock() {
            if queue.len() < MAX_PENDING_BLOCKS {
                queue.push(BlockRecord {
                    rule_id,
                    host,
                    path,
                    ip,
                });
            }
        }
    }

    pub async fn decide(
        &self,
        state: &AppState,
        host: &str,
        path: &str,
        method: &str,
        ip: &str,
        headers: &HashMap<String, String>,
    ) -> Result<dymini_panel_core::RateDecision, ApiError> {
        self.refresh(state).await?;
        let rules = self.rules.read().unwrap_or_else(|p| p.into_inner()).clone();
        let now = unix_ms();
        let decision = {
            let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
            if buckets.len() >= MAX_BUCKETS {
                // Evict entries idle for more than 1 hour to bound memory under IP floods.
                let cutoff = now.saturating_sub(3_600_000);
                buckets.retain(|_, b| b.updated_ms >= cutoff);
                if buckets.len() >= MAX_BUCKETS {
                    buckets.clear();
                }
            }
            decide_rate(
                &rules,
                &RateRequest {
                    host,
                    path,
                    method,
                    ip,
                    headers,
                    now_ms: now,
                },
                &mut buckets,
            )
        };
        if let Some(id) = decision
            .blocked_by
            .as_deref()
            .and_then(|id| id.parse::<Uuid>().ok())
        {
            *self
                .blocked
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(id)
                .or_default() += 1;
        }
        if !decision.allowed_by.is_empty() {
            let mut allowed = self.allowed.lock().unwrap_or_else(|p| p.into_inner());
            for id in &decision.allowed_by {
                if let Ok(id) = id.parse::<Uuid>() {
                    *allowed.entry(id).or_default() += 1;
                }
            }
        }
        Ok(decision)
    }

    async fn refresh(&self, state: &AppState) -> Result<(), ApiError> {
        let mut loaded = self.loaded.lock().await;
        if loaded.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) {
            return Ok(());
        }
        let rows = sqlx::query!(
            r#"
            SELECT id, host, path_prefix, methods, limit_count, window_secs, burst, key_kind, header_name
            FROM rate_limit_rules
            WHERE enabled
            ORDER BY created_at
            "#
        )
        .fetch_all(&state.pool)
        .await
        .map_err(ApiError::database)?;
        let mut rules = Vec::with_capacity(rows.len());
        for row in rows {
            rules.push(RateRule {
                id: row.id.to_string(),
                host: row.host.unwrap_or_default(),
                path_prefix: row.path_prefix,
                methods: row.methods,
                limit: u32::try_from(row.limit_count).unwrap_or(1),
                window_secs: u32::try_from(row.window_secs).unwrap_or(60),
                burst: u32::try_from(row.burst).unwrap_or(0),
                key: if row.key_kind == "header" {
                    RateKey::Header
                } else {
                    RateKey::Ip
                },
                header_name: row.header_name.unwrap_or_default(),
            });
        }
        *self.rules.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(rules);
        *loaded = Some(Instant::now());
        Ok(())
    }

    pub async fn flush(&self, state: &AppState) -> Result<(), ApiError> {
        let allowed = std::mem::take(&mut *self.allowed.lock().unwrap_or_else(|p| p.into_inner()));
        let blocked = std::mem::take(&mut *self.blocked.lock().unwrap_or_else(|p| p.into_inner()));
        let blocks = std::mem::take(
            &mut *self
                .pending_blocks
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        let now = chrono::Utc::now();
        let bucket =
            chrono::DateTime::from_timestamp(now.timestamp() - now.timestamp().rem_euclid(60), 0)
                .unwrap_or(now);
        let mut ids = allowed.keys().copied().collect::<Vec<_>>();
        ids.extend(blocked.keys().copied());
        ids.sort();
        ids.dedup();
        for id in ids {
            let allowed = i64::try_from(*allowed.get(&id).unwrap_or(&0)).unwrap_or(i64::MAX);
            let blocked = i64::try_from(*blocked.get(&id).unwrap_or(&0)).unwrap_or(i64::MAX);
            if allowed == 0 && blocked == 0 {
                continue;
            }
            sqlx::query!(
                r#"
                INSERT INTO rate_limit_samples (rule_id, bucket, allowed, blocked)
                VALUES ($1, $2, $3, $4)
                ON CONFLICT (rule_id, bucket)
                DO UPDATE SET allowed = rate_limit_samples.allowed + EXCLUDED.allowed,
                              blocked = rate_limit_samples.blocked + EXCLUDED.blocked
                "#,
                id,
                bucket,
                allowed,
                blocked,
            )
            .execute(&state.pool)
            .await
            .map_err(ApiError::database)?;
        }
        if !blocks.is_empty() {
            let mut rule_ids = Vec::with_capacity(blocks.len());
            let mut hosts = Vec::with_capacity(blocks.len());
            let mut paths = Vec::with_capacity(blocks.len());
            let mut ips = Vec::with_capacity(blocks.len());
            for block in blocks {
                rule_ids.push(block.rule_id);
                hosts.push(block.host);
                paths.push(block.path);
                ips.push(block.ip);
            }
            let _ = sqlx::query(
                "INSERT INTO rate_limit_blocks (rule_id, host, path, ip) \
                 SELECT * FROM UNNEST($1::uuid[], $2::text[], $3::text[], $4::text[])",
            )
            .bind(&rule_ids)
            .bind(&hosts)
            .bind(&paths)
            .bind(&ips)
            .execute(&state.pool)
            .await;
        }
        let http = self.http_requests.swap(0, Ordering::Relaxed);
        let ip = self.ip_requests.swap(0, Ordering::Relaxed);
        if http > 0 || ip > 0 {
            sqlx::query!(
                r#"
                UPDATE edge_counters
                SET http_requests = http_requests + $1,
                    ip_requests = ip_requests + $2,
                    updated_at = now()
                WHERE id = TRUE
                "#,
                i64::try_from(http).unwrap_or(i64::MAX),
                i64::try_from(ip).unwrap_or(i64::MAX),
            )
            .execute(&state.pool)
            .await
            .map_err(ApiError::database)?;
        }
        sqlx::query!(
            r#"DELETE FROM rate_limit_blocks WHERE created_at < now() - interval '24 hours'"#
        )
        .execute(&state.pool)
        .await
        .map_err(ApiError::database)?;
        Ok(())
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn memory() -> Arc<EdgeMemory> {
    Arc::new(EdgeMemory::default())
}
