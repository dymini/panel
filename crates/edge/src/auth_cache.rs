//! Bounded, sharded, positive-only keyed-HMAC cache for HTTP Basic Auth.
//!
//! Bcrypt verification is intentionally slow (50-250ms per check). Without a
//! cache, even 16 concurrent authenticated requests exhaust the blocking pool
//! and trigger 503 responses. This cache stores only *successful* verifications
//! keyed by `HMAC-SHA256(process_key, hash || 0 || user || 0 || password)` with
//! a short TTL, so plaintext passwords never live in memory, invalid attempts
//! cannot evict valid entries, and hash changes invalidate immediately.

use std::time::{Duration, Instant};

use aws_lc_rs::hmac;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;

const SHARDS: usize = 16;
const MAX_PER_SHARD: usize = 256; // 4,096 cached credential tuples total
const DEFAULT_TTL: Duration = Duration::from_secs(60);

pub struct BasicAuthCache {
    key: hmac::Key,
    ttl: Duration,
    shards: [RwLock<FxHashMap<[u8; 32], Instant>>; SHARDS],
}

impl Default for BasicAuthCache {
    fn default() -> Self {
        Self::new(DEFAULT_TTL)
    }
}

impl BasicAuthCache {
    pub fn new(ttl: Duration) -> Self {
        let secret = dymini_panel_core::random_bytes::<32>();
        let key = hmac::Key::new(hmac::HMAC_SHA256, &secret);
        Self {
            key,
            ttl,
            shards: std::array::from_fn(|_| RwLock::new(FxHashMap::default())),
        }
    }

    #[inline]
    pub fn digest(&self, hash: &str, user: &str, password: &[u8]) -> [u8; 32] {
        let mut ctx = hmac::Context::with_key(&self.key);
        ctx.update(hash.as_bytes());
        ctx.update(&[0]);
        ctx.update(user.as_bytes());
        ctx.update(&[0]);
        ctx.update(password);
        let tag = ctx.sign();
        let mut out = [0u8; 32];
        out.copy_from_slice(tag.as_ref());
        out
    }

    #[inline]
    pub fn contains(&self, digest: &[u8; 32]) -> bool {
        let shard = &self.shards[(digest[0] as usize) & (SHARDS - 1)];
        let guard = shard.read();
        guard
            .get(digest)
            .is_some_and(|expires| Instant::now() < *expires)
    }

    pub fn insert(&self, digest: [u8; 32]) {
        let now = Instant::now();
        let expires = now + self.ttl;
        let shard = &self.shards[(digest[0] as usize) & (SHARDS - 1)];
        let mut guard = shard.write();
        if guard.len() >= MAX_PER_SHARD {
            guard.retain(|_, exp| now < *exp);
            if guard.len() >= MAX_PER_SHARD {
                guard.clear();
            }
        }
        guard.insert(digest, expires);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_positive_verifications_and_invalidates_on_hash_or_expiry() {
        let cache = BasicAuthCache::new(Duration::from_millis(40));
        let d1 = cache.digest("$2b$10$hash1", "alice", b"secret");
        let d2 = cache.digest("$2b$10$hash2", "alice", b"secret");
        let d3 = cache.digest("$2b$10$hash1", "alice", b"wrong");
        assert!(!cache.contains(&d1));
        cache.insert(d1);
        assert!(cache.contains(&d1));
        assert!(!cache.contains(&d2));
        assert!(!cache.contains(&d3));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!cache.contains(&d1));
    }
}
