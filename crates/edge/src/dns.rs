//! Fast in-process async DNS cache with single-flight coalescing and
//! immediate error-triggered invalidation for Docker container upstreams.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use tokio::net::TcpStream;
use tokio::sync::Notify;

use crate::net::configure_tcp_stream;

const DNS_TTL: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct UpstreamTarget {
    pub id: u64,
    pub host: Arc<str>,
    pub port: u16,
    pub literal_ip: Option<IpAddr>,
    pub host_header: http::header::HeaderValue,
}

impl UpstreamTarget {
    pub fn new(host: &str, port: u16) -> anyhow::Result<Self> {
        let host_arc: Arc<str> = Arc::from(host);
        let literal_ip = host.parse::<IpAddr>().ok();
        let authority_str = if literal_ip.is_some_and(|ip| ip.is_ipv6()) {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let host_header = http::header::HeaderValue::from_str(&authority_str)?;
        let id = hash_upstream(host, port);
        Ok(Self {
            id,
            host: host_arc,
            port,
            literal_ip,
            host_header,
        })
    }

    pub fn authority_string(&self) -> String {
        if self.literal_ip.is_some_and(|ip| ip.is_ipv6()) {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Deep-clone heap buffers so a Thread-per-Core worker gets exclusive
    /// ownership of its own refcount cache lines (zero cross-core MESI traffic).
    pub fn deep_clone(&self) -> Self {
        Self {
            id: self.id,
            host: Arc::from(self.host.as_ref()),
            port: self.port,
            literal_ip: self.literal_ip,
            host_header: http::header::HeaderValue::from_bytes(self.host_header.as_bytes())
                .expect("validated host header"),
        }
    }
}

#[inline]
fn hash_upstream(host: &str, port: u16) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = rustc_hash::FxHasher::default();
    host.hash(&mut hasher);
    port.hash(&mut hasher);
    hasher.finish()
}

struct CacheEntry {
    addrs: SmallVec<[IpAddr; 4]>,
    expires_at: Instant,
    next_idx: AtomicUsize,
}

impl CacheEntry {
    #[inline]
    fn pick(&self, port: u16) -> Option<SocketAddr> {
        let len = self.addrs.len();
        if len == 0 {
            return None;
        }
        let idx = if len == 1 {
            0
        } else {
            self.next_idx.fetch_add(1, Ordering::Relaxed) % len
        };
        Some(SocketAddr::new(self.addrs[idx], port))
    }
}

pub struct DnsCache {
    entries: RwLock<FxHashMap<Arc<str>, Arc<CacheEntry>>>,
    inflight: Mutex<FxHashMap<Arc<str>, Arc<Notify>>>,
}

impl Default for DnsCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DnsCache {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(FxHashMap::default()),
            inflight: Mutex::new(FxHashMap::default()),
        }
    }

    #[inline]
    pub fn invalidate(&self, host: &str) {
        self.entries.write().remove(host);
    }

    async fn resolve(&self, host: &Arc<str>, port: u16) -> io::Result<(SocketAddr, bool)> {
        let now = Instant::now();
        if let Some(entry) = self.entries.read().get(host.as_ref()).cloned() {
            if now < entry.expires_at {
                if let Some(addr) = entry.pick(port) {
                    return Ok((addr, true));
                }
            }
        }

        // Single-flight coalescing so concurrent cold misses share one lookup.
        let waiter = {
            let mut inflight = self.inflight.lock();
            if let Some(notify) = inflight.get(host.as_ref()) {
                Some(notify.clone())
            } else {
                inflight.insert(host.clone(), Arc::new(Notify::new()));
                None
            }
        };

        if let Some(notify) = waiter {
            notify.notified().await;
            if let Some(entry) = self.entries.read().get(host.as_ref()).cloned() {
                if let Some(addr) = entry.pick(port) {
                    return Ok((addr, true));
                }
            }
            // Fall through to direct lookup if leader failed.
            return self.resolve_fresh(host, port).await.map(|a| (a, false));
        }

        let result = self.resolve_fresh(host, port).await;
        if let Some(notify) = self.inflight.lock().remove(host.as_ref()) {
            notify.notify_waiters();
        }
        result.map(|addr| (addr, false))
    }

    async fn resolve_fresh(&self, host: &Arc<str>, port: u16) -> io::Result<SocketAddr> {
        let mut addrs: SmallVec<[IpAddr; 4]> = SmallVec::new();
        for addr in tokio::net::lookup_host((host.as_ref(), port)).await? {
            if !addrs.contains(&addr.ip()) {
                addrs.push(addr.ip());
            }
        }
        // Prefer IPv4 first when both IPv4 and IPv6 exist (e.g. `localhost` in tests/Docker).
        addrs.sort_by_key(|ip| i32::from(ip.is_ipv6()));
        let first = addrs.first().copied().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("DNS returned no addresses for {host}"),
            )
        })?;
        let entry = Arc::new(CacheEntry {
            addrs,
            expires_at: Instant::now() + DNS_TTL,
            next_idx: AtomicUsize::new(0),
        });
        self.entries.write().insert(host.clone(), entry);
        Ok(SocketAddr::new(first, port))
    }

    /// Connect to `target` using the DNS cache. On a connect error against a
    /// cached IP, immediately invalidates the cache entry and retries once with
    /// a fresh resolution so rolling container redeploys recover without delay.
    pub async fn connect(&self, target: &UpstreamTarget) -> io::Result<TcpStream> {
        if let Some(ip) = target.literal_ip {
            let stream = tokio::time::timeout(
                CONNECT_TIMEOUT,
                TcpStream::connect(SocketAddr::new(ip, target.port)),
            )
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream connect timed out"))??;
            configure_tcp_stream(&stream);
            return Ok(stream);
        }

        let (addr, from_cache) = self.resolve(&target.host, target.port).await?;
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                configure_tcp_stream(&stream);
                Ok(stream)
            }
            first_err => {
                if !from_cache {
                    return match first_err {
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "upstream connect timed out",
                        )),
                        Ok(Ok(_)) => unreachable!(),
                    };
                }
                // Cached IP may be stale after container recreate: invalidate and retry once.
                self.invalidate(&target.host);
                let fresh = self.resolve_fresh(&target.host, target.port).await?;
                if fresh == addr {
                    return match first_err {
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "upstream connect timed out",
                        )),
                        Ok(Ok(_)) => unreachable!(),
                    };
                }
                let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(fresh))
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "upstream connect timed out")
                    })??;
                configure_tcp_stream(&stream);
                Ok(stream)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolves_and_caches_localhost_and_literals() {
        let cache = DnsCache::new();
        let (addr, from_cache) = cache.resolve(&Arc::from("localhost"), 8080).await.unwrap();
        assert!(!from_cache);
        assert_eq!(addr.port(), 8080);

        let (addr2, from_cache2) = cache.resolve(&Arc::from("localhost"), 8080).await.unwrap();
        assert!(from_cache2);
        assert_eq!(addr, addr2);

        cache.invalidate("localhost");
        let (_, from_cache3) = cache.resolve(&Arc::from("localhost"), 8080).await.unwrap();
        assert!(!from_cache3);
    }
}
