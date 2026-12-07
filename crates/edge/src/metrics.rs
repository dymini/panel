//! Lock-free log-linear HDR latency histogram and atomic counters exposed over
//! an optional internal HTTP endpoint (`--metrics-listen`) so the panel can read
//! accurate `p50`/`p95`/`p99` latency, RPS, and 5xx rates without parsing 100%
//! of JSON access logs in Postgres.

use std::convert::Infallible;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use dymini_panel_core::CachePurge;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::body::{bytes_response, empty_response, EdgeBody};
use crate::cache::EdgeCache;

/// 128 log-linear buckets spanning 0 .. ~134s with 8 sub-buckets per power of 2
/// (< 6.25% max relative error, 1 KiB fixed RAM, ~5 ns per observation).
const HIST_BUCKETS: usize = 128;
const SUB_BITS: u32 = 3; // 8 sub-buckets per power-of-2 octave
const SUB_COUNT: usize = 1 << SUB_BITS;
/// Base bucket width = 16 µs (first 8 linear buckets cover 0..128 µs).
const BASE_SHIFT: u32 = 14; // 2^14 ns = 16,384 ns

pub struct LatencyHistogram {
    buckets: [AtomicU64; HIST_BUCKETS],
    count: AtomicU64,
    sum_ns: AtomicU64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    pub fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            sum_ns: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn bucket_index(ns: u64) -> usize {
        let scaled = ns >> BASE_SHIFT;
        if scaled < SUB_COUNT as u64 {
            return scaled as usize;
        }
        let msb = 63 - scaled.leading_zeros();
        let octave = (msb - SUB_BITS) as usize;
        let sub = ((scaled >> (msb - SUB_BITS)) as usize) & (SUB_COUNT - 1);
        let idx = (octave + 1) * SUB_COUNT + sub;
        idx.min(HIST_BUCKETS - 1)
    }

    #[inline]
    pub fn bucket_upper_ns(idx: usize) -> u64 {
        if idx < SUB_COUNT {
            return ((idx as u64) + 1) << BASE_SHIFT;
        }
        let octave = (idx / SUB_COUNT) - 1;
        let sub = (idx % SUB_COUNT) as u64;
        let base = (SUB_COUNT as u64 + sub + 1)
            .saturating_mul(1u64.checked_shl(octave as u32).unwrap_or(u64::MAX));
        base.saturating_mul(1u64 << BASE_SHIFT)
    }

    #[inline]
    pub fn record_ns(&self, ns: u64) {
        let idx = Self::bucket_index(ns);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_ns.fetch_add(ns, Ordering::Relaxed);
    }

    pub fn percentile_ms(&self, p: f64) -> f64 {
        let mut counts = [0u64; HIST_BUCKETS];
        let mut total = 0u64;
        for (i, b) in self.buckets.iter().enumerate() {
            let v = b.load(Ordering::Relaxed);
            counts[i] = v;
            total += v;
        }
        if total == 0 {
            return 0.0;
        }
        let target = ((total as f64) * p.clamp(0.0, 1.0)).ceil() as u64;
        let target = target.max(1);
        let mut cum = 0u64;
        for (i, &c) in counts.iter().enumerate() {
            cum += c;
            if cum >= target {
                let hi = Self::bucket_upper_ns(i) as f64;
                let lo = if i == 0 {
                    0.0
                } else {
                    Self::bucket_upper_ns(i - 1) as f64
                };
                // Midpoint interpolation within the bucket.
                return ((lo + hi) * 0.5) / 1_000_000.0;
            }
        }
        Self::bucket_upper_ns(HIST_BUCKETS - 1) as f64 / 1_000_000.0
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    pub fn sum_seconds(&self) -> f64 {
        self.sum_ns.load(Ordering::Relaxed) as f64 / 1_000_000_000.0
    }
}

#[derive(Default)]
pub struct HostMetrics {
    pub requests: AtomicU64,
    pub http_5xx: AtomicU64,
    pub rate_limited: AtomicU64,
    pub latency: LatencyHistogram,
}

pub struct EdgeMetrics {
    pub requests_total: AtomicU64,
    pub http_2xx: AtomicU64,
    pub http_3xx: AtomicU64,
    pub http_4xx: AtomicU64,
    pub http_5xx: AtomicU64,
    pub rate_limited: AtomicU64,
    pub gate_denied: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub active_connections: AtomicU64,
    pub latency: LatencyHistogram,
    hosts: RwLock<FxHashMap<Arc<str>, Arc<HostMetrics>>>,
}

impl Default for EdgeMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl EdgeMetrics {
    pub fn new() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            http_2xx: AtomicU64::new(0),
            http_3xx: AtomicU64::new(0),
            http_4xx: AtomicU64::new(0),
            http_5xx: AtomicU64::new(0),
            rate_limited: AtomicU64::new(0),
            gate_denied: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            active_connections: AtomicU64::new(0),
            latency: LatencyHistogram::new(),
            hosts: RwLock::new(FxHashMap::default()),
        }
    }

    pub fn host_handle(&self, host: &Arc<str>) -> Arc<HostMetrics> {
        if let Some(existing) = self.hosts.read().get(host).cloned() {
            return existing;
        }
        let mut write = self.hosts.write();
        write.entry(host.clone()).or_default().clone()
    }

    #[inline]
    pub fn record_request(&self, host: Option<&HostMetrics>, status: u16, duration_ns: u64) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        match status {
            200..=299 => self.http_2xx.fetch_add(1, Ordering::Relaxed),
            300..=399 => self.http_3xx.fetch_add(1, Ordering::Relaxed),
            400..=499 => self.http_4xx.fetch_add(1, Ordering::Relaxed),
            500..=599 => self.http_5xx.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
        self.latency.record_ns(duration_ns);
        if let Some(entry) = host {
            entry.requests.fetch_add(1, Ordering::Relaxed);
            if status >= 500 {
                entry.http_5xx.fetch_add(1, Ordering::Relaxed);
            }
            if status == 429 {
                entry.rate_limited.fetch_add(1, Ordering::Relaxed);
            }
            entry.latency.record_ns(duration_ns);
        }
    }

    pub fn render_prometheus(&self, dropped_logs: u64, cache: Option<&EdgeCache>) -> String {
        let mut out = String::with_capacity(2048);
        let _ = writeln!(
            out,
            "# HELP dymini_edge_requests_total Total HTTP requests handled by Dymini Edge.\n\
             # TYPE dymini_edge_requests_total counter\n\
             dymini_edge_requests_total {}\n\
             # TYPE dymini_edge_responses_total counter\n\
             dymini_edge_responses_total{{class=\"2xx\"}} {}\n\
             dymini_edge_responses_total{{class=\"3xx\"}} {}\n\
             dymini_edge_responses_total{{class=\"4xx\"}} {}\n\
             dymini_edge_responses_total{{class=\"5xx\"}} {}\n\
             # TYPE dymini_edge_rate_limited_total counter\n\
             dymini_edge_rate_limited_total {}\n\
             # TYPE dymini_edge_gate_denied_total counter\n\
             dymini_edge_gate_denied_total {}\n\
             # TYPE dymini_edge_cache_hits_total counter\n\
             dymini_edge_cache_hits_total {}\n\
             # TYPE dymini_edge_cache_misses_total counter\n\
             dymini_edge_cache_misses_total {}\n\
             # TYPE dymini_edge_active_connections gauge\n\
             dymini_edge_active_connections {}\n\
             # TYPE dymini_edge_access_logs_dropped_total counter\n\
             dymini_edge_access_logs_dropped_total {}\n\
             # TYPE dymini_edge_request_duration_ms summary\n\
             dymini_edge_request_duration_ms{{quantile=\"0.5\"}} {:.3}\n\
             dymini_edge_request_duration_ms{{quantile=\"0.95\"}} {:.3}\n\
             dymini_edge_request_duration_ms{{quantile=\"0.99\"}} {:.3}\n\
             dymini_edge_request_duration_ms_sum {:.6}\n\
             dymini_edge_request_duration_ms_count {}",
            self.requests_total.load(Ordering::Relaxed),
            self.http_2xx.load(Ordering::Relaxed),
            self.http_3xx.load(Ordering::Relaxed),
            self.http_4xx.load(Ordering::Relaxed),
            self.http_5xx.load(Ordering::Relaxed),
            self.rate_limited.load(Ordering::Relaxed),
            self.gate_denied.load(Ordering::Relaxed),
            self.cache_hits.load(Ordering::Relaxed),
            self.cache_misses.load(Ordering::Relaxed),
            self.active_connections.load(Ordering::Relaxed),
            dropped_logs,
            self.latency.percentile_ms(0.50),
            self.latency.percentile_ms(0.95),
            self.latency.percentile_ms(0.99),
            self.latency.sum_seconds() * 1000.0,
            self.latency.count(),
        );
        if let Some(cache) = cache {
            let stats = cache.stats();
            let _ = writeln!(
                out,
                "# TYPE dymini_edge_cache_objects gauge\n\
                 dymini_edge_cache_objects {}\n\
                 # TYPE dymini_edge_cache_bytes gauge\n\
                 dymini_edge_cache_bytes {}\n\
                 # TYPE dymini_edge_cache_budget_bytes gauge\n\
                 dymini_edge_cache_budget_bytes {}",
                stats.objects, stats.bytes, stats.budget_bytes
            );
        }
        let snapshot: Vec<(Arc<str>, Arc<HostMetrics>)> = self
            .hosts
            .read()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !snapshot.is_empty() {
            let _ = writeln!(
                out,
                "# TYPE dymini_edge_host_requests_total counter\n\
                 # TYPE dymini_edge_host_http_5xx_total counter\n\
                 # TYPE dymini_edge_host_latency_p95_ms gauge"
            );
            for (host, m) in snapshot {
                let _ = writeln!(
                    out,
                    "dymini_edge_host_requests_total{{host=\"{host}\"}} {}\n\
                     dymini_edge_host_http_5xx_total{{host=\"{host}\"}} {}\n\
                     dymini_edge_host_latency_p95_ms{{host=\"{host}\"}} {:.3}",
                    m.requests.load(Ordering::Relaxed),
                    m.http_5xx.load(Ordering::Relaxed),
                    m.latency.percentile_ms(0.95),
                );
            }
        }
        out
    }

    pub fn render_json(&self, dropped_logs: u64, cache: Option<&EdgeCache>) -> Vec<u8> {
        let hosts: serde_json::Map<String, serde_json::Value> = self
            .hosts
            .read()
            .iter()
            .map(|(host, m)| {
                (
                    host.to_string(),
                    serde_json::json!({
                        "requests": m.requests.load(Ordering::Relaxed),
                        "http_5xx": m.http_5xx.load(Ordering::Relaxed),
                        "rate_limited": m.rate_limited.load(Ordering::Relaxed),
                        "p50_ms": m.latency.percentile_ms(0.50),
                        "p95_ms": m.latency.percentile_ms(0.95),
                        "p99_ms": m.latency.percentile_ms(0.99),
                    }),
                )
            })
            .collect();
        let cache_stats = cache.map(|c| {
            let s = c.stats();
            serde_json::json!({
                "objects": s.objects,
                "bytes": s.bytes,
                "budget_bytes": s.budget_bytes,
            })
        });
        serde_json::to_vec(&serde_json::json!({
            "requests": self.requests_total.load(Ordering::Relaxed),
            "http_2xx": self.http_2xx.load(Ordering::Relaxed),
            "http_3xx": self.http_3xx.load(Ordering::Relaxed),
            "http_4xx": self.http_4xx.load(Ordering::Relaxed),
            "http_5xx": self.http_5xx.load(Ordering::Relaxed),
            "rate_limited": self.rate_limited.load(Ordering::Relaxed),
            "gate_denied": self.gate_denied.load(Ordering::Relaxed),
            "cache_hits": self.cache_hits.load(Ordering::Relaxed),
            "cache_misses": self.cache_misses.load(Ordering::Relaxed),
            "cache": cache_stats,
            "active_connections": self.active_connections.load(Ordering::Relaxed),
            "access_logs_dropped": dropped_logs,
            "latency_p50_ms": self.latency.percentile_ms(0.50),
            "latency_p95_ms": self.latency.percentile_ms(0.95),
            "latency_p99_ms": self.latency.percentile_ms(0.99),
            "hosts": hosts,
        }))
        .unwrap_or_default()
    }
}

pub async fn serve_metrics(
    addr: SocketAddr,
    metrics: Arc<EdgeMetrics>,
    cache: Option<Arc<EdgeCache>>,
    dropped_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    mut drain: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(%addr, "edge metrics listener ready");
    loop {
        tokio::select! {
            biased;
            _ = drain.changed() => break,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { break };
                let metrics = metrics.clone();
                let cache = cache.clone();
                let dropped_fn = dropped_fn.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let metrics = metrics.clone();
                        let cache = cache.clone();
                        let dropped_fn = dropped_fn.clone();
                        async move {
                            let resp: Response<EdgeBody> = match (req.method(), req.uri().path()) {
                                (&Method::GET, "/metrics") => {
                                    let body =
                                        metrics.render_prometheus(dropped_fn(), cache.as_deref());
                                    let mut r = bytes_response(StatusCode::OK, Bytes::from(body));
                                    r.headers_mut().insert(
                                        http::header::CONTENT_TYPE,
                                        http::header::HeaderValue::from_static(
                                            "text/plain; version=0.0.4; charset=utf-8",
                                        ),
                                    );
                                    r
                                }
                                (&Method::GET, "/stats") => {
                                    let body = metrics.render_json(dropped_fn(), cache.as_deref());
                                    let mut r = bytes_response(StatusCode::OK, Bytes::from(body));
                                    r.headers_mut().insert(
                                        http::header::CONTENT_TYPE,
                                        http::header::HeaderValue::from_static("application/json"),
                                    );
                                    r
                                }
                                (&Method::POST, "/cache/purge") => {
                                    handle_cache_purge(req, cache.as_deref()).await
                                }
                                _ => empty_response(StatusCode::NOT_FOUND),
                            };
                            Ok::<_, Infallible>(resp)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_cache_purge(
    req: Request<Incoming>,
    cache: Option<&EdgeCache>,
) -> Response<EdgeBody> {
    let Some(cache) = cache else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let mut body = req.into_body();
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return empty_response(StatusCode::BAD_REQUEST);
        };
        if let Some(data) = frame.data_ref() {
            if buf.len() + data.len() > 64 * 1024 {
                return empty_response(StatusCode::PAYLOAD_TOO_LARGE);
            }
            buf.extend_from_slice(data);
        }
    }
    let Ok(purge) = serde_json::from_slice::<CachePurge>(&buf) else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let removed = cache.purge(&purge);
    let payload = serde_json::to_vec(&serde_json::json!({ "removed": removed }))
        .unwrap_or_else(|_| b"{}".to_vec());
    let mut r = bytes_response(StatusCode::OK, Bytes::from(payload));
    r.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/json"),
    );
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_histogram_tracks_quantiles_accurately() {
        let hist = LatencyHistogram::new();
        // Record 900 requests at 1 ms, 90 requests at 10 ms, 10 requests at 100 ms.
        for _ in 0..900 {
            hist.record_ns(1_000_000);
        }
        for _ in 0..90 {
            hist.record_ns(10_000_000);
        }
        for _ in 0..10 {
            hist.record_ns(100_000_000);
        }
        let p50 = hist.percentile_ms(0.50);
        let p95 = hist.percentile_ms(0.95);
        let p99 = hist.percentile_ms(0.99);
        assert!((0.85..=1.15).contains(&p50), "p50={p50}");
        assert!((8.5..=11.5).contains(&p95), "p95={p95}");
        assert!((8.5..=115.0).contains(&p99), "p99={p99}");
        assert_eq!(hist.count(), 1000);
    }
}
