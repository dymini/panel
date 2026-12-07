//! Sharded upstream HTTP/1.1 & HTTP/2 connection pool replacing
//! `hyper_util::client::legacy::Client`'s single global pool mutex.
//!
//! Key properties:
//! - 32 lock-independent shards indexed by thread-local worker affinity (zero
//!   cross-core mutex contention).
//! - Keyed by pre-hashed `UpstreamTarget::id` (`u64`) — no `Uri::builder()`
//!   re-serialization or authority re-parsing on the hot path.
//! - LIFO checkout maximizes CPU cache locality and avoids stale idle sockets.
//! - Automatic `ReturnConn` hook returns HTTP/1.1 `SendRequest` back to the
//!   originating shard as soon as the response body reaches EOF (and drops
//!   dirty sockets if dropped mid-stream).
//! - Up to 1,024 idle HTTP/1.1 connections per upstream across shards.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use http::{Request, Response, Version};
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;

use crate::body::{EdgeBody, PooledIncoming};
use crate::dns::{DnsCache, UpstreamTarget};

const SHARDS: usize = 32;
const MAX_IDLE_PER_HOST_PER_SHARD: usize = 32; // 32 * 32 = 1,024 idle conns per upstream
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const H1_MAX_BUF_SIZE: usize = 64 * 1024;
const H2_STREAM_WINDOW: u32 = 256 * 1024;
const H2_CONN_WINDOW: u32 = 2 * 1024 * 1024;
const H2_MAX_FRAME_SIZE: u32 = 32 * 1024;

static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD_SHARD: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) & (SHARDS - 1);
}

#[inline]
pub fn current_shard() -> usize {
    THREAD_SHARD.with(|id| *id)
}

struct IdleH1 {
    host: Arc<str>,
    port: u16,
    sender: http1::SendRequest<EdgeBody>,
    idle_since: Instant,
}

struct H2Entry {
    host: Arc<str>,
    port: u16,
    sender: http2::SendRequest<EdgeBody>,
}

#[derive(Default)]
struct PoolShard {
    h1: FxHashMap<u64, VecDeque<IdleH1>>,
    h2: FxHashMap<u64, Vec<H2Entry>>,
}

impl PoolShard {
    fn checkout_h1(
        &mut self,
        target: &UpstreamTarget,
        now: Instant,
    ) -> Option<http1::SendRequest<EdgeBody>> {
        let queue = self.h1.get_mut(&target.id)?;
        // Evict stale entries from the oldest end first.
        while let Some(front) = queue.front() {
            if now.duration_since(front.idle_since) >= IDLE_TIMEOUT || front.sender.is_closed() {
                queue.pop_front();
            } else {
                break;
            }
        }
        // LIFO checkout from the hottest end.
        while let Some(entry) = queue.pop_back() {
            if entry.port == target.port
                && entry.host.as_ref() == target.host.as_ref()
                && !entry.sender.is_closed()
                && now.duration_since(entry.idle_since) < IDLE_TIMEOUT
            {
                return Some(entry.sender);
            }
        }
        None
    }

    fn checkin_h1(
        &mut self,
        id: u64,
        host: Arc<str>,
        port: u16,
        sender: http1::SendRequest<EdgeBody>,
    ) {
        if sender.is_closed() {
            return;
        }
        let now = Instant::now();
        let queue = self.h1.entry(id).or_default();
        while queue.len() >= MAX_IDLE_PER_HOST_PER_SHARD {
            queue.pop_front();
        }
        queue.push_back(IdleH1 {
            host,
            port,
            sender,
            idle_since: now,
        });
    }

    fn checkout_h2(&mut self, target: &UpstreamTarget) -> Option<http2::SendRequest<EdgeBody>> {
        let list = self.h2.get_mut(&target.id)?;
        list.retain(|entry| !entry.sender.is_closed());
        list.iter()
            .find(|entry| entry.port == target.port && entry.host.as_ref() == target.host.as_ref())
            .map(|entry| entry.sender.clone())
    }

    fn store_h2(&mut self, target: &UpstreamTarget, sender: http2::SendRequest<EdgeBody>) {
        let list = self.h2.entry(target.id).or_default();
        list.retain(|entry| !entry.sender.is_closed());
        if list.len() < 4 {
            list.push(H2Entry {
                host: target.host.clone(),
                port: target.port,
                sender,
            });
        }
    }
}

pub struct ReturnConn {
    pool: Arc<UpstreamPool>,
    shard: usize,
    id: u64,
    host: Arc<str>,
    port: u16,
    sender: Option<http1::SendRequest<EdgeBody>>,
}

impl ReturnConn {
    #[inline]
    pub fn release(&mut self) {
        if let Some(sender) = self.sender.take() {
            if !sender.is_closed() {
                self.pool.shards[self.shard].lock().checkin_h1(
                    self.id,
                    self.host.clone(),
                    self.port,
                    sender,
                );
            }
        }
    }
}

pub struct UpstreamPool {
    dns: DnsCache,
    shards: [Mutex<PoolShard>; SHARDS],
}

impl Default for UpstreamPool {
    fn default() -> Self {
        Self::new()
    }
}

impl UpstreamPool {
    pub fn new() -> Self {
        Self {
            dns: DnsCache::new(),
            shards: std::array::from_fn(|_| Mutex::new(PoolShard::default())),
        }
    }

    /// Send an HTTP/1.1 request to `target`, reusing a hot connection from the
    /// thread's shard when possible. For non-upgrade responses, wraps the
    /// response body in `PooledIncoming` so the connection automatically returns
    /// to the pool the instant the body reaches EOF.
    pub async fn send_http1(
        self: &Arc<Self>,
        target: &UpstreamTarget,
        mut request: Request<EdgeBody>,
        allow_upgrade: bool,
    ) -> Result<Response<EdgeBody>, ()> {
        *request.version_mut() = Version::HTTP_11;
        let shard = current_shard();

        // Try reusing an idle pooled connection (verify readiness BEFORE sending
        // so non-replayable streaming request bodies are never lost to stale sockets).
        let mut sender = None;
        if !allow_upgrade {
            let now = Instant::now();
            loop {
                let candidate = self.shards[shard].lock().checkout_h1(target, now);
                let Some(mut cand) = candidate else {
                    break;
                };
                if cand.ready().await.is_ok() {
                    sender = Some(cand);
                    break;
                }
            }
        }

        let mut sender = match sender {
            Some(s) => s,
            None => self
                .connect_http1(target, allow_upgrade)
                .await
                .map_err(|_| ())?,
        };

        let response = sender.send_request(request).await.map_err(|_| ())?;
        if allow_upgrade {
            // Do NOT return upgraded (or upgrade-capable) connections to the HTTP pool.
            return Ok(response.map(EdgeBody::incoming));
        }

        let return_conn = ReturnConn {
            pool: Arc::clone(self),
            shard,
            id: target.id,
            host: target.host.clone(),
            port: target.port,
            sender: Some(sender),
        };
        Ok(response.map(|incoming| EdgeBody::pooled(PooledIncoming::new(incoming, return_conn))))
    }

    async fn connect_http1(
        &self,
        target: &UpstreamTarget,
        allow_upgrade: bool,
    ) -> anyhow::Result<http1::SendRequest<EdgeBody>> {
        let stream = self.dns.connect(target).await?;
        let (mut sender, conn) = http1::Builder::new()
            .writev(true)
            .max_buf_size(H1_MAX_BUF_SIZE)
            .handshake(TokioIo::new(stream))
            .await?;
        if allow_upgrade {
            tokio::spawn(async move {
                let _ = conn.with_upgrades().await;
            });
        } else {
            tokio::spawn(async move {
                let _ = conn.await;
            });
        }
        sender.ready().await?;
        Ok(sender)
    }

    /// Send an HTTP/2 (gRPC) request over a multiplexed H2 upstream connection.
    pub async fn send_http2(
        &self,
        target: &UpstreamTarget,
        mut request: Request<EdgeBody>,
    ) -> Result<Response<Incoming>, ()> {
        *request.version_mut() = Version::HTTP_2;
        let shard = current_shard();

        let existing = self.shards[shard].lock().checkout_h2(target);
        let mut sender = if let Some(mut s) = existing {
            if s.ready().await.is_ok() {
                s
            } else {
                let s = self.connect_http2(target).await.map_err(|_| ())?;
                self.shards[shard].lock().store_h2(target, s.clone());
                s
            }
        } else {
            let s = self.connect_http2(target).await.map_err(|_| ())?;
            self.shards[shard].lock().store_h2(target, s.clone());
            s
        };
        sender.ready().await.map_err(|_| ())?;
        sender.send_request(request).await.map_err(|_| ())
    }

    async fn connect_http2(
        &self,
        target: &UpstreamTarget,
    ) -> anyhow::Result<http2::SendRequest<EdgeBody>> {
        let stream = self.dns.connect(target).await?;
        let (mut sender, conn) = http2::Builder::new(TokioExecutor::new())
            .timer(TokioTimer::new())
            .initial_stream_window_size(H2_STREAM_WINDOW)
            .initial_connection_window_size(H2_CONN_WINDOW)
            .adaptive_window(true)
            .max_frame_size(H2_MAX_FRAME_SIZE)
            .keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(15))
            .handshake(TokioIo::new(stream))
            .await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        sender.ready().await?;
        Ok(sender)
    }
}
