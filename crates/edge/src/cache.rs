//! Zero-hop in-process L1 HTTP cache for `dymini-edge`.
//!
//! Shares the exact [`CacheDocument`], [`CachePolicy`], and [`CachePurge`]
//! decision logic from `dymini-panel-core` so every cache rule, cookie bypass,
//! content-type check, `Vary` check, and `Accept-Encoding` variant behaves
//! identically to `dymini-panel-cache`, while eliminating the extra TCP/HTTP
//! container hop on both HITs and MISSes.
//!
//! Concurrency & memory design:
//! - 64 lock-independent `parking_lot::RwLock<CacheShard>` shards.
//! - Cache HITs take only a shared read lock and clone a reference-counted
//!   [`Bytes`] buffer (zero body copy).
//! - Global `tick` advances only on writes, and hot reads skip writing
//!   `last_access` when already equal to `tick`, eliminating cross-core cache
//!   line bouncing on hot keys.
//! - Hard memory ceiling (`budget_bytes`) enforced via cross-shard LRU eviction.

use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use bytes::{Bytes, BytesMut};
use dymini_panel_core::{
    encoding_class, CacheDocument, CachePurge, CacheRequest, CacheRule, Freshness, RequestDecision,
    DEFAULT_CACHE_CAP_BYTES, DEFAULT_MEMORY_BYTES,
};
use http::header::{self, HeaderName, HeaderValue};
use http::{HeaderMap, Response, StatusCode};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHasher};
use smallvec::SmallVec;

use crate::body::{bytes_response, EdgeBody};
use crate::dns::UpstreamTarget;

const SHARDS: usize = 64;
/// Maximum single object size kept in L1 RAM (objects larger than this stream through).
pub const MAX_L1_OBJECT_BYTES: usize = 4 * 1024 * 1024;
const HEADER_X_CACHE: HeaderName = HeaderName::from_static("x-cache");

pub struct CompiledCache {
    doc: CacheDocument,
    site_targets: Vec<Option<UpstreamTarget>>,
    policy_by_site: Vec<Option<usize>>,
}

impl CompiledCache {
    fn empty() -> Self {
        Self {
            doc: CacheDocument::default(),
            site_targets: Vec::new(),
            policy_by_site: Vec::new(),
        }
    }

    fn compile(doc: CacheDocument) -> Self {
        let mut site_targets = Vec::with_capacity(doc.sites.len());
        let mut policy_by_site = Vec::with_capacity(doc.sites.len());
        for site in &doc.sites {
            let target = parse_upstream_target(&site.upstream);
            let policy_idx = doc.policies.iter().position(|p| p.id == site.policy);
            site_targets.push(target);
            policy_by_site.push(policy_idx);
        }
        Self {
            doc,
            site_targets,
            policy_by_site,
        }
    }

    fn match_site_indices(&self, host: &str, path: &str) -> Option<(usize, usize)> {
        if self.doc.sites.is_empty() {
            return None;
        }
        let mut best: Option<(usize, usize)> = None;
        for (idx, site) in self.doc.sites.iter().enumerate() {
            if site.host.eq_ignore_ascii_case(host) && prefix_matches(&site.path_prefix, path) {
                let len = site.path_prefix.len();
                if best.is_none_or(|(_, best_len)| len > best_len) {
                    best = Some((idx, len));
                }
            }
        }
        let (site_idx, _) = best?;
        let policy_idx = self.policy_by_site[site_idx]?;
        self.site_targets[site_idx].as_ref()?;
        Some((site_idx, policy_idx))
    }

    #[inline]
    pub fn target(&self, site_idx: usize) -> &UpstreamTarget {
        self.site_targets[site_idx]
            .as_ref()
            .expect("validated site target")
    }

    #[inline]
    pub fn rule(&self, policy_idx: usize, rule_idx: usize) -> &CacheRule {
        &self.doc.policies[policy_idx].rules[rule_idx]
    }
}

fn parse_upstream_target(upstream: &str) -> Option<UpstreamTarget> {
    let (host, port) = upstream.rsplit_once(':')?;
    let port = port.parse::<u16>().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    UpstreamTarget::new(host, port).ok()
}

fn prefix_matches(prefix: &str, path: &str) -> bool {
    prefix == "/"
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/') || prefix.ends_with('/'))
}

pub struct CachedObject {
    pub host: Arc<str>,
    pub encoding: &'static str,
    pub key: Box<str>,
    pub status: StatusCode,
    pub headers: Arc<[(HeaderName, HeaderValue)]>,
    pub body: Bytes,
    pub stored_at: Instant,
    pub fresh_until: Instant,
    pub stale_revalidate_until: Instant,
    pub stale_error_until: Instant,
    pub size: u64,
    last_access: AtomicU64,
}

impl CachedObject {
    pub fn to_response(&self, x_cache: &'static str, now: Instant) -> Response<EdgeBody> {
        let mut response = bytes_response(self.status, self.body.clone());
        let headers = response.headers_mut();
        headers.reserve(self.headers.len() + 2);
        for (name, value) in self.headers.iter() {
            headers.append(name.clone(), value.clone());
        }
        let age_secs = now.saturating_duration_since(self.stored_at).as_secs();
        let mut age_buf = itoa::Buffer::new();
        if let Ok(age_val) = HeaderValue::from_str(age_buf.format(age_secs)) {
            headers.insert(header::AGE, age_val);
        }
        headers.insert(HEADER_X_CACHE, HeaderValue::from_static(x_cache));
        response
    }
}

#[derive(Default)]
struct CacheShard {
    entries: FxHashMap<u64, SmallVec<[Arc<CachedObject>; 1]>>,
}

pub enum CachePlan {
    /// Request bypasses cache but should be forwarded directly to `origin`
    /// with `X-Cache: BYPASS`.
    Bypass {
        compiled: Arc<CompiledCache>,
        site_idx: usize,
    },
    /// Request matched a cacheable rule; look up or populate L1 cache using `origin`.
    Lookup {
        compiled: Arc<CompiledCache>,
        site_idx: usize,
        policy_idx: usize,
        rule_idx: usize,
        key: String,
        encoding: &'static str,
        max_store_bytes: usize,
    },
}

pub enum LookupResult {
    Hit(Arc<CachedObject>),
    Stale(Arc<CachedObject>),
    Miss,
}

#[derive(Debug, Clone, Copy)]
pub struct CacheStats {
    pub objects: u64,
    pub bytes: u64,
    pub budget_bytes: u64,
}

pub struct EdgeCache {
    rules: ArcSwap<CompiledCache>,
    shards: [RwLock<CacheShard>; SHARDS],
    total_bytes: AtomicU64,
    total_objects: AtomicU64,
    budget_bytes: AtomicU64,
    memory_override: Option<u64>,
    tick: AtomicU64,
}

impl EdgeCache {
    pub fn empty(memory_override: Option<u64>) -> Self {
        let budget = memory_override
            .unwrap_or(DEFAULT_MEMORY_BYTES)
            .max(1024 * 1024);
        Self {
            rules: ArcSwap::from_pointee(CompiledCache::empty()),
            shards: std::array::from_fn(|_| RwLock::new(CacheShard::default())),
            total_bytes: AtomicU64::new(0),
            total_objects: AtomicU64::new(0),
            budget_bytes: AtomicU64::new(budget),
            memory_override,
            tick: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub fn from_document(doc: CacheDocument, memory_override: Option<u64>) -> Self {
        let budget = compute_budget(&doc, memory_override);
        Self {
            rules: ArcSwap::from_pointee(CompiledCache::compile(doc)),
            shards: std::array::from_fn(|_| RwLock::new(CacheShard::default())),
            total_bytes: AtomicU64::new(0),
            total_objects: AtomicU64::new(0),
            budget_bytes: AtomicU64::new(budget),
            memory_override,
            tick: AtomicU64::new(1),
        }
    }

    pub fn reload_bytes(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let text = std::str::from_utf8(bytes)?;
        let doc = CacheDocument::parse(text)?;
        let budget = compute_budget(&doc, self.memory_override);
        self.rules.store(Arc::new(CompiledCache::compile(doc)));
        self.budget_bytes.store(budget, Ordering::Relaxed);
        self.evict_to_budget();
        Ok(())
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            objects: self.total_objects.load(Ordering::Relaxed),
            bytes: self.total_bytes.load(Ordering::Relaxed),
            budget_bytes: self.budget_bytes.load(Ordering::Relaxed),
        }
    }

    /// Evaluate whether `host` + `path` matches a configured [`CacheSite`].
    /// Returns `None` when the request is not managed by the cache policy.
    pub fn plan(
        &self,
        host: &str,
        method: &str,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        is_websocket: bool,
    ) -> Option<CachePlan> {
        let compiled = self.rules.load_full();
        let (site_idx, policy_idx) = compiled.match_site_indices(host, path)?;
        if is_websocket {
            return Some(CachePlan::Bypass { compiled, site_idx });
        }
        let policy = &compiled.doc.policies[policy_idx];
        let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
        let authorization = headers.contains_key(header::AUTHORIZATION);
        let decision = policy.decide(&CacheRequest {
            method,
            path,
            query,
            cookie,
            authorization,
        });
        match decision {
            RequestDecision::Bypass(_) => Some(CachePlan::Bypass { compiled, site_idx }),
            RequestDecision::Lookup { rule, key } => {
                let accept_encoding = headers
                    .get(header::ACCEPT_ENCODING)
                    .and_then(|v| v.to_str().ok());
                let encoding = encoding_class(accept_encoding);
                let max_store_bytes = usize::try_from(policy.max_object_bytes())
                    .unwrap_or(MAX_L1_OBJECT_BYTES)
                    .min(MAX_L1_OBJECT_BYTES);
                Some(CachePlan::Lookup {
                    compiled,
                    site_idx,
                    policy_idx,
                    rule_idx: rule,
                    key,
                    encoding,
                    max_store_bytes,
                })
            }
        }
    }

    /// Look up `(host, encoding, key)` under a shared read lock only.
    pub fn lookup(&self, host: &str, encoding: &'static str, key: &str) -> LookupResult {
        let hash = hash_cache_key(host, encoding, key);
        let shard = &self.shards[(hash as usize) & (SHARDS - 1)];
        let guard = shard.read();
        let Some(bucket) = guard.entries.get(&hash) else {
            return LookupResult::Miss;
        };
        let Some(obj) = bucket.iter().find(|obj| {
            obj.encoding == encoding && obj.key.as_ref() == key && obj.host.as_ref() == host
        }) else {
            return LookupResult::Miss;
        };
        let now = Instant::now();
        if now < obj.fresh_until {
            let t = self.tick.load(Ordering::Relaxed);
            if obj.last_access.load(Ordering::Relaxed) < t {
                obj.last_access.store(t, Ordering::Relaxed);
            }
            return LookupResult::Hit(obj.clone());
        }
        if now < obj.stale_revalidate_until || now < obj.stale_error_until {
            return LookupResult::Stale(obj.clone());
        }
        LookupResult::Miss
    }

    /// Store a storable response in L1 RAM, enforcing the memory budget via LRU eviction.
    #[allow(clippy::too_many_arguments)]
    pub fn store(
        &self,
        host: Arc<str>,
        encoding: &'static str,
        key: String,
        status: StatusCode,
        headers: &HeaderMap,
        body: Bytes,
        freshness: Freshness,
    ) {
        let budget = self.budget_bytes.load(Ordering::Relaxed);
        if budget == 0 {
            return;
        }
        let stored_headers = collect_storable_headers(headers);
        let header_bytes: usize = stored_headers
            .iter()
            .map(|(k, v)| k.as_str().len() + v.len() + 32)
            .sum();
        let size = (body.len() + header_bytes + key.len() + host.len() + 128) as u64;
        if size > budget {
            return;
        }

        let hash = hash_cache_key(&host, encoding, &key);
        let now = Instant::now();
        let fresh_until = now + Duration::from_secs(u64::from(freshness.ttl_secs));
        let stale_revalidate_until =
            fresh_until + Duration::from_secs(u64::from(freshness.stale_while_revalidate_secs));
        let stale_error_until =
            fresh_until + Duration::from_secs(u64::from(freshness.stale_if_error_secs));
        // Advance `tick` by 2 so a subsequent read promotes `last_access` to `tick`
        // (strictly ahead of newer unread inserts at `tick - 1`), while repeated reads
        // of hot keys perform zero atomic writes once `last_access == tick`.
        let t = self.tick.fetch_add(2, Ordering::Relaxed) + 1;

        let obj = Arc::new(CachedObject {
            host: host.clone(),
            encoding,
            key: key.into_boxed_str(),
            status,
            headers: stored_headers,
            body,
            stored_at: now,
            fresh_until,
            stale_revalidate_until,
            stale_error_until,
            size,
            last_access: AtomicU64::new(t),
        });

        let shard = &self.shards[(hash as usize) & (SHARDS - 1)];
        {
            let mut guard = shard.write();
            let bucket = guard.entries.entry(hash).or_default();
            if let Some(existing) = bucket.iter_mut().find(|item| {
                item.encoding == encoding
                    && item.key.as_ref() == obj.key.as_ref()
                    && item.host.as_ref() == host.as_ref()
            }) {
                let old_size = existing.size;
                *existing = obj;
                if size >= old_size {
                    self.total_bytes
                        .fetch_add(size - old_size, Ordering::Relaxed);
                } else {
                    self.total_bytes
                        .fetch_sub(old_size - size, Ordering::Relaxed);
                }
            } else {
                bucket.push(obj);
                self.total_bytes.fetch_add(size, Ordering::Relaxed);
                self.total_objects.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.evict_to_budget();
    }

    pub fn purge(&self, purge: &CachePurge) -> u64 {
        let host = purge.host.to_ascii_lowercase();
        let mut removed = 0u64;
        for shard in &self.shards {
            let mut guard = shard.write();
            let mut removed_bytes = 0u64;
            let mut removed_count = 0u64;
            guard.entries.retain(|_, bucket| {
                bucket.retain(|obj| {
                    if obj.host.as_ref() != host {
                        return true;
                    }
                    let matches = purge.all
                        || purge.paths.iter().any(|p| p == obj.key.as_ref())
                        || purge
                            .prefix
                            .as_deref()
                            .is_some_and(|prefix| obj.key.starts_with(prefix));
                    if matches {
                        removed_bytes += obj.size;
                        removed_count += 1;
                        false
                    } else {
                        true
                    }
                });
                !bucket.is_empty()
            });
            if removed_count > 0 {
                self.total_bytes.fetch_sub(removed_bytes, Ordering::Relaxed);
                self.total_objects
                    .fetch_sub(removed_count, Ordering::Relaxed);
                removed += removed_count;
            }
        }
        removed
    }

    fn evict_to_budget(&self) {
        let budget = self.budget_bytes.load(Ordering::Relaxed);
        let mut safety = 0usize;
        while self.total_bytes.load(Ordering::Relaxed) > budget && safety < 4096 {
            safety += 1;
            let mut oldest: Option<(usize, u64, usize, u64)> = None;
            for (shard_idx, shard) in self.shards.iter().enumerate() {
                let guard = shard.read();
                for (&hash, bucket) in &guard.entries {
                    for (pos, obj) in bucket.iter().enumerate() {
                        let ts = obj.last_access.load(Ordering::Relaxed);
                        if oldest.is_none_or(|(_, _, _, best_ts)| ts < best_ts) {
                            oldest = Some((shard_idx, hash, pos, ts));
                        }
                    }
                }
            }
            let Some((shard_idx, hash, pos, _)) = oldest else {
                break;
            };
            let mut guard = self.shards[shard_idx].write();
            let mut remove_bucket = false;
            if let Some(bucket) = guard.entries.get_mut(&hash) {
                if pos < bucket.len() {
                    let evicted = bucket.swap_remove(pos);
                    self.total_bytes.fetch_sub(evicted.size, Ordering::Relaxed);
                    self.total_objects.fetch_sub(1, Ordering::Relaxed);
                }
                remove_bucket = bucket.is_empty();
            }
            if remove_bucket {
                guard.entries.remove(&hash);
            }
        }
    }
}

fn compute_budget(doc: &CacheDocument, memory_override: Option<u64>) -> u64 {
    if let Some(explicit) = memory_override {
        return explicit.max(1024 * 1024);
    }
    doc.memory_max_bytes
        .unwrap_or(DEFAULT_MEMORY_BYTES)
        .clamp(1024 * 1024, DEFAULT_CACHE_CAP_BYTES)
}

#[inline]
fn hash_cache_key(host: &str, encoding: &str, key: &str) -> u64 {
    let mut hasher = FxHasher::default();
    host.hash(&mut hasher);
    0u8.hash(&mut hasher);
    encoding.hash(&mut hasher);
    0u8.hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

fn collect_storable_headers(headers: &HeaderMap) -> Arc<[(HeaderName, HeaderValue)]> {
    let mut out = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        if *name == header::SET_COOKIE
            || *name == header::AGE
            || *name == HEADER_X_CACHE
            || *name == header::TRANSFER_ENCODING
            || *name == header::CONNECTION
        {
            continue;
        }
        out.push((name.clone(), value.clone()));
    }
    Arc::from(out)
}

/// Evaluate whether an upstream response may be stored in L1 cache.
pub fn response_freshness(
    rule: &CacheRule,
    path: &str,
    status: StatusCode,
    headers: &HeaderMap,
) -> Option<Freshness> {
    let joined = |name: HeaderName| -> Option<String> {
        let mut iter = headers.get_all(name).iter().filter_map(|v| v.to_str().ok());
        let first = iter.next()?;
        let mut out = String::from(first);
        for next in iter {
            out.push_str(", ");
            out.push_str(next);
        }
        Some(out)
    };
    if !rule.stores_content_type(path, joined(header::CONTENT_TYPE).as_deref()) {
        return None;
    }
    rule.freshness(
        status.as_u16(),
        joined(header::CACHE_CONTROL).as_deref(),
        headers.contains_key(header::SET_COOKIE),
        joined(header::VARY).as_deref(),
    )
}

/// Merge buffered chunks into a single `Bytes` with zero copy when there is 0 or 1 chunk.
pub fn coalesce_chunks(mut chunks: Vec<Bytes>, total_len: usize) -> Bytes {
    match chunks.len() {
        0 => Bytes::new(),
        1 => chunks.pop().expect("len == 1"),
        _ => {
            let mut out = BytesMut::with_capacity(total_len);
            for chunk in chunks {
                out.extend_from_slice(&chunk);
            }
            out.freeze()
        }
    }
}

pub fn set_x_cache(headers: &mut HeaderMap, value: &'static str) {
    headers.insert(HEADER_X_CACHE, HeaderValue::from_static(value));
}

#[cfg(test)]
mod tests {
    use dymini_panel_core::{CachePolicy, CacheSite, RuleAction, RuleMatch, RuleMode};

    use super::*;

    fn sample_doc() -> CacheDocument {
        CacheDocument {
            version: 1,
            memory_max_bytes: Some(2 * 1024 * 1024),
            disk_max_bytes: None,
            sites: vec![CacheSite {
                host: "shop.example.com".into(),
                path_prefix: "/".into(),
                upstream: "127.0.0.1:8080".into(),
                policy: "static".into(),
            }],
            policies: vec![CachePolicy {
                id: "static".into(),
                name: "Static".into(),
                max_object_bytes: Some(1024 * 1024),
                rules: vec![CacheRule {
                    name: "assets".into(),
                    matcher: RuleMatch {
                        path_prefixes: vec!["/assets".into()],
                        extensions: vec![],
                        path_glob: None,
                    },
                    action: RuleAction {
                        mode: RuleMode::Cache,
                        ttl_secs: 60,
                        respect_origin: true,
                        ..Default::default()
                    },
                }],
            }],
        }
    }

    #[test]
    fn stores_hits_separates_encodings_and_purges() {
        let cache = EdgeCache::from_document(sample_doc(), Some(2 * 1024 * 1024));
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/css"));
        let freshness = Freshness {
            ttl_secs: 60,
            stale_while_revalidate_secs: 0,
            stale_if_error_secs: 0,
        };
        cache.store(
            Arc::from("shop.example.com"),
            "gzip",
            "/assets/app.css".into(),
            StatusCode::OK,
            &headers,
            Bytes::from_static(b"gzipped-css"),
            freshness,
        );
        cache.store(
            Arc::from("shop.example.com"),
            "identity",
            "/assets/app.css".into(),
            StatusCode::OK,
            &headers,
            Bytes::from_static(b"plain-css"),
            freshness,
        );
        assert_eq!(cache.stats().objects, 2);

        match cache.lookup("shop.example.com", "gzip", "/assets/app.css") {
            LookupResult::Hit(obj) => assert_eq!(obj.body.as_ref(), b"gzipped-css"),
            _ => panic!("expected gzip hit"),
        }
        match cache.lookup("shop.example.com", "identity", "/assets/app.css") {
            LookupResult::Hit(obj) => assert_eq!(obj.body.as_ref(), b"plain-css"),
            _ => panic!("expected identity hit"),
        }

        let removed = cache.purge(&CachePurge {
            host: "shop.example.com".into(),
            paths: vec![],
            prefix: Some("/assets/".into()),
            all: false,
        });
        assert_eq!(removed, 2);
        assert_eq!(cache.stats().objects, 0);
        assert_eq!(cache.stats().bytes, 0);
    }

    #[test]
    fn evicts_lru_when_over_budget() {
        let cache = EdgeCache::from_document(sample_doc(), Some(1024 * 1024));
        let headers = HeaderMap::new();
        let freshness = Freshness {
            ttl_secs: 60,
            stale_while_revalidate_secs: 0,
            stale_if_error_secs: 0,
        };
        let chunk = Bytes::from(vec![b'x'; 400 * 1024]);
        cache.store(
            Arc::from("shop.example.com"),
            "identity",
            "/assets/1".into(),
            StatusCode::OK,
            &headers,
            chunk.clone(),
            freshness,
        );
        cache.store(
            Arc::from("shop.example.com"),
            "identity",
            "/assets/2".into(),
            StatusCode::OK,
            &headers,
            chunk.clone(),
            freshness,
        );
        // Touch /assets/1 so /assets/2 becomes the LRU candidate.
        assert!(matches!(
            cache.lookup("shop.example.com", "identity", "/assets/1"),
            LookupResult::Hit(_)
        ));
        // Insert a 3rd 400 KiB item -> total 1.2 MiB > 1 MiB budget, so /assets/2 is evicted.
        cache.store(
            Arc::from("shop.example.com"),
            "identity",
            "/assets/3".into(),
            StatusCode::OK,
            &headers,
            chunk,
            freshness,
        );
        assert!(matches!(
            cache.lookup("shop.example.com", "identity", "/assets/1"),
            LookupResult::Hit(_)
        ));
        assert!(matches!(
            cache.lookup("shop.example.com", "identity", "/assets/2"),
            LookupResult::Miss
        ));
        assert!(matches!(
            cache.lookup("shop.example.com", "identity", "/assets/3"),
            LookupResult::Hit(_)
        ));
        assert!(cache.stats().bytes <= 1024 * 1024);
    }
}
