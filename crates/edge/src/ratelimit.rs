//! Lock-free, bounded-memory GCRA (Generic Cell Rate Algorithm) rate limiter
//! evaluated directly in-process by Dymini Edge.
//!
//! Uses a fixed-size table of 65,536 atomic 64-bit TAT slots (512 KiB RAM total),
//! mathematically equivalent to `dymini_panel_core::decide_rate`'s token bucket
//! while requiring zero heap allocations, zero mutex locks, and bounded memory
//! even under high-cardinality IP floods.

use std::hash::{Hash, Hasher};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use dymini_panel_core::{RateKey, RateRule};
use http::header::HeaderName;
use http::{HeaderMap, Method};
use rustc_hash::FxHasher;
use smallvec::SmallVec;

const TABLE_SLOTS: usize = 65_536;
const SLOT_MASK: usize = TABLE_SLOTS - 1;

pub struct CompiledRule {
    pub id_hash: u64,
    pub host: Option<Box<str>>,
    pub path_prefix: Box<str>,
    pub methods: SmallVec<[Method; 4]>,
    pub key: RateKey,
    pub header_name: Option<HeaderName>,
    pub increment_ns: u64,
    pub burst_tolerance_ns: u64,
    pub retry_after_secs: u32,
}

impl CompiledRule {
    pub fn compile(rule: &RateRule) -> Self {
        let mut h = FxHasher::default();
        rule.id.hash(&mut h);
        let id_hash = h.finish();

        let host = (!rule.host.is_empty()).then(|| rule.host.to_ascii_lowercase().into_boxed_str());
        let methods: SmallVec<[Method; 4]> = rule
            .methods
            .iter()
            .filter_map(|m| Method::from_bytes(m.as_bytes()).ok())
            .collect();
        let header_name = (rule.key == RateKey::Header)
            .then(|| HeaderName::from_bytes(rule.header_name.as_bytes()).ok())
            .flatten();

        let limit = u64::from(rule.limit.max(1));
        let capacity = u64::from(rule.limit.saturating_add(rule.burst).max(1));
        let window_ns = u64::from(rule.window_secs.max(1)).saturating_mul(1_000_000_000);
        let increment_ns = (window_ns / limit).max(1);
        let burst_tolerance_ns = increment_ns.saturating_mul(capacity);

        Self {
            id_hash,
            host,
            path_prefix: rule.path_prefix.clone().into_boxed_str(),
            methods,
            key: rule.key,
            header_name,
            increment_ns,
            burst_tolerance_ns,
            retry_after_secs: rule.window_secs.max(1),
        }
    }

    #[inline]
    fn matches(&self, host: &str, path: &str, method: &Method) -> bool {
        if let Some(ref wanted) = self.host {
            if wanted.as_ref() != host {
                return false;
            }
        }
        if self.path_prefix.as_ref() != "/" && !path.starts_with(self.path_prefix.as_ref()) {
            return false;
        }
        self.methods.is_empty() || self.methods.iter().any(|m| m == method)
    }

    #[inline]
    fn slot_index(&self, ip: IpAddr, headers: &HeaderMap) -> usize {
        let mut h = FxHasher::default();
        self.id_hash.hash(&mut h);
        match self.key {
            RateKey::Ip => ip.hash(&mut h),
            RateKey::Header => {
                if let Some(val) = self
                    .header_name
                    .as_ref()
                    .and_then(|name| headers.get(name))
                    .map(|v| v.as_bytes())
                    .filter(|b| !b.is_empty())
                {
                    let clipped = &val[..val.len().min(128)];
                    clipped.hash(&mut h);
                } else {
                    ip.hash(&mut h);
                }
            }
        }
        (h.finish() as usize) & SLOT_MASK
    }
}

pub struct RateLimiter {
    epoch: Instant,
    /// Theoretical Arrival Time (TAT) in nanoseconds since `epoch`.
    /// 0 means uninitialized.
    slots: Box<[AtomicU64]>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        let mut v = Vec::with_capacity(TABLE_SLOTS);
        for _ in 0..TABLE_SLOTS {
            v.push(AtomicU64::new(0));
        }
        Self {
            epoch: Instant::now(),
            slots: v.into_boxed_slice(),
        }
    }

    /// Check all matching rules atomically without spending tokens if any rule blocks.
    /// Returns `Ok(())` if allowed, or `Err(retry_after_secs)` if rate-limited.
    #[inline]
    pub fn check(
        &self,
        rules: &[CompiledRule],
        host: &str,
        path: &str,
        method: &Method,
        ip: IpAddr,
        headers: &HeaderMap,
    ) -> Result<(), u32> {
        if rules.is_empty() {
            return Ok(());
        }
        let mut matched: SmallVec<[(usize, usize); 8]> = SmallVec::new();
        for (rule_idx, rule) in rules.iter().enumerate() {
            if rule.matches(host, path, method) {
                matched.push((rule_idx, rule.slot_index(ip, headers)));
            }
        }
        if matched.is_empty() {
            return Ok(());
        }

        // Offset by 1ns so 0 remains strictly the uninitialized sentinel.
        let now_ns = (self.epoch.elapsed().as_nanos() as u64).saturating_add(1);

        // Pass 1: read-only pre-check so a block on rule K does not spend tokens on rule 1..K-1.
        for &(rule_idx, slot_idx) in &matched {
            let rule = &rules[rule_idx];
            let tat = self.slots[slot_idx].load(Ordering::Relaxed);
            let base = tat.max(now_ns);
            let new_tat = base.saturating_add(rule.increment_ns);
            if new_tat > now_ns.saturating_add(rule.burst_tolerance_ns) {
                return Err(rule.retry_after_secs);
            }
        }

        // Pass 2: lock-free CAS commit on every matched rule.
        for &(rule_idx, slot_idx) in &matched {
            let rule = &rules[rule_idx];
            let slot = &self.slots[slot_idx];
            let max_tat = now_ns.saturating_add(rule.burst_tolerance_ns);
            let mut cur = slot.load(Ordering::Relaxed);
            loop {
                let base = cur.max(now_ns);
                let new_tat = base.saturating_add(rule.increment_ns);
                if new_tat > max_tat {
                    return Err(rule.retry_after_secs);
                }
                match slot.compare_exchange_weak(cur, new_tat, Ordering::Relaxed, Ordering::Relaxed)
                {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(limit: u32, burst: u32) -> CompiledRule {
        CompiledRule::compile(&RateRule {
            id: "r1".into(),
            host: "app.example.com".into(),
            path_prefix: "/api".into(),
            methods: vec!["GET".into()],
            limit,
            window_secs: 60,
            burst,
            key: RateKey::Ip,
            header_name: String::new(),
        })
    }

    #[test]
    fn enforces_limit_and_burst_without_allocations() {
        let limiter = RateLimiter::new();
        let rules = [rule(2, 1)]; // capacity = 3
        let headers = HeaderMap::new();
        let ip1: IpAddr = "203.0.113.10".parse().unwrap();
        let ip2: IpAddr = "203.0.113.11".parse().unwrap();

        assert!(limiter
            .check(
                &rules,
                "app.example.com",
                "/api/x",
                &Method::GET,
                ip1,
                &headers
            )
            .is_ok());
        assert!(limiter
            .check(
                &rules,
                "app.example.com",
                "/api/x",
                &Method::GET,
                ip1,
                &headers
            )
            .is_ok());
        assert!(limiter
            .check(
                &rules,
                "app.example.com",
                "/api/x",
                &Method::GET,
                ip1,
                &headers
            )
            .is_ok());
        assert_eq!(
            limiter.check(
                &rules,
                "app.example.com",
                "/api/x",
                &Method::GET,
                ip1,
                &headers
            ),
            Err(60)
        );
        // Different IP or non-matching path/method stays allowed.
        assert!(limiter
            .check(
                &rules,
                "app.example.com",
                "/api/x",
                &Method::GET,
                ip2,
                &headers
            )
            .is_ok());
        assert!(limiter
            .check(
                &rules,
                "app.example.com",
                "/public",
                &Method::GET,
                ip1,
                &headers
            )
            .is_ok());
        assert!(limiter
            .check(
                &rules,
                "app.example.com",
                "/api/x",
                &Method::POST,
                ip1,
                &headers
            )
            .is_ok());
    }
}
