use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};
use base64::Engine;
use bytes::Bytes;
use dymini_panel_core::{access_path_bypasses, TlsMode};
use dymini_panel_edge::auth_cache::BasicAuthCache;
use dymini_panel_edge::http::{
    is_websocket, normalize_path, origin_uri, parse_host_into, remove_hop_headers, routing_path,
    set_websocket_headers, upstream_uri, FORWARDED_STRIP_HEADERS, HEADER_X_FORWARDED_FOR,
    HEADER_X_FORWARDED_HOST, HEADER_X_FORWARDED_METHOD, HEADER_X_FORWARDED_PORT,
    HEADER_X_FORWARDED_PROTO, HEADER_X_FORWARDED_URI, HEADER_X_REAL_IP, IDENTITY_HEADER_NAMES,
};
use http::header::{self, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::access_log::{AccessLogger, AccessRecord};
use crate::body::{bytes_response, empty_response, redirect_response, EdgeBody};
use crate::cache::{
    coalesce_chunks, response_freshness, set_x_cache, CachePlan, EdgeCache, LookupResult,
};
use crate::config::{GateTarget, Route, Snapshot};
use crate::dns::DnsCache;
use crate::metrics::{EdgeMetrics, HostMetrics};
use crate::pool::WorkerPool;
use crate::ratelimit::RateLimiter;

const WS_RELAY_BUF_BYTES: usize = 32 * 1024;

pub struct Proxy {
    pub routes: ArcSwap<Snapshot>,
    routes_gen: AtomicU64,
    pub challenge: ArcSwapOption<crate::acme::Challenge>,
    pub access_log: AccessLogger,
    pub metrics: Arc<EdgeMetrics>,
    pub metrics_enabled: bool,
    pub cache: Option<Arc<EdgeCache>>,
    dns: Arc<DnsCache>,
    rate_limiter: RateLimiter,
    auth_slots: Arc<Semaphore>,
    auth_cache: BasicAuthCache,
}

/// Per-worker proxy handle owned exclusively by one Thread-per-Core worker.
///
/// Holds a worker-private deep-cloned [`Snapshot`] (refreshed lazily whenever
/// `Proxy::routes_gen` advances on reload) and an exclusive [`WorkerPool`],
/// eliminating cross-core reference-count and pool-lock contention across CPU
/// cores on the hot request path.
pub struct WorkerProxy {
    pub shared: Arc<Proxy>,
    pool: Arc<WorkerPool>,
    local_gen: AtomicU64,
    local_routes: ArcSwap<Snapshot>,
}

pub struct Peer {
    pub address: IpAddr,
    pub ip_header: HeaderValue,
    pub server_name: Option<Arc<str>>,
    pub proto_header: HeaderValue,
    pub port_header: HeaderValue,
    pub connection_slot: Arc<OwnedSemaphorePermit>,
}

impl Peer {
    pub fn new(
        address: IpAddr,
        server_name: Option<Arc<str>>,
        connection_slot: OwnedSemaphorePermit,
    ) -> Self {
        let ip_header = HeaderValue::from_str(&address.to_string()).expect("valid IP header");
        let (proto_header, port_header) = if server_name.is_some() {
            (
                HeaderValue::from_static("https"),
                HeaderValue::from_static("443"),
            )
        } else {
            (
                HeaderValue::from_static("http"),
                HeaderValue::from_static("80"),
            )
        };
        Self {
            address,
            ip_header,
            server_name,
            proto_header,
            port_header,
            connection_slot: Arc::new(connection_slot),
        }
    }
}

impl Proxy {
    #[cfg(test)]
    pub fn new(
        snapshot: Snapshot,
        access_log: AccessLogger,
        metrics: Arc<EdgeMetrics>,
        metrics_enabled: bool,
    ) -> Self {
        Self::with_cache(snapshot, access_log, metrics, metrics_enabled, None)
    }

    pub fn with_cache(
        snapshot: Snapshot,
        access_log: AccessLogger,
        metrics: Arc<EdgeMetrics>,
        metrics_enabled: bool,
        cache: Option<Arc<EdgeCache>>,
    ) -> Self {
        Self {
            routes: ArcSwap::from_pointee(snapshot),
            routes_gen: AtomicU64::new(1),
            challenge: ArcSwapOption::empty(),
            access_log,
            metrics,
            metrics_enabled,
            cache,
            dns: Arc::new(DnsCache::new()),
            rate_limiter: RateLimiter::new(),
            auth_slots: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(1, |cpus| cpus.get().clamp(1, 8)),
            )),
            auth_cache: BasicAuthCache::default(),
        }
    }

    /// Publish a newly reloaded [`Snapshot`] and bump the generation counter so
    /// each Thread-per-Core worker refreshes its worker-private copy lazily.
    pub fn store_snapshot(&self, snapshot: Snapshot) {
        self.routes.store(Arc::new(snapshot));
        self.routes_gen.fetch_add(1, Ordering::Release);
    }

    /// Construct an exclusive per-worker proxy handle backed by a worker-private
    /// deep-cloned snapshot and exclusive [`WorkerPool`].
    pub fn worker(self: &Arc<Self>) -> Arc<WorkerProxy> {
        let gen = self.routes_gen.load(Ordering::Acquire);
        let local = self.routes.load().clone_for_worker();
        Arc::new(WorkerProxy {
            shared: Arc::clone(self),
            pool: Arc::new(WorkerPool::new(Arc::clone(&self.dns))),
            local_gen: AtomicU64::new(gen),
            local_routes: ArcSwap::from_pointee(local),
        })
    }
}

impl WorkerProxy {
    #[inline]
    pub fn load_snapshot(&self) -> arc_swap::Guard<Arc<Snapshot>> {
        let gen = self.shared.routes_gen.load(Ordering::Acquire);
        if self.local_gen.load(Ordering::Relaxed) != gen {
            let fresh = self.shared.routes.load();
            self.local_routes.store(Arc::new(fresh.clone_for_worker()));
            self.local_gen.store(gen, Ordering::Relaxed);
        }
        self.local_routes.load()
    }

    #[inline]
    pub fn tls_config(&self) -> Arc<rustls::ServerConfig> {
        self.load_snapshot().tls.clone()
    }

    pub async fn serve(&self, request: Request<Incoming>, peer: &Peer) -> Response<EdgeBody> {
        let logging = self.shared.access_log.is_enabled();
        let timing = logging || self.shared.metrics_enabled;
        let started = timing.then(Instant::now);
        if request.method() == Method::CONNECT {
            return empty_response(StatusCode::METHOD_NOT_ALLOWED);
        }
        let mut host_buf = [0u8; 253];
        let Some(host) = request_host(&request, peer.server_name.as_deref(), &mut host_buf) else {
            return empty_response(StatusCode::BAD_REQUEST);
        };
        if let Some(sni) = peer.server_name.as_deref() {
            if !sni.eq_ignore_ascii_case(host) {
                return empty_response(StatusCode::MISDIRECTED_REQUEST);
            }
        }
        if peer.server_name.is_none() && request.method() == Method::GET {
            if let Some(token) = request
                .uri()
                .path()
                .strip_prefix(crate::acme::CHALLENGE_PREFIX)
            {
                if let Some(challenge) = self.shared.challenge.load().as_ref() {
                    if challenge.host == host && challenge.token == token {
                        return bytes_response(
                            StatusCode::OK,
                            Bytes::copy_from_slice(challenge.value.as_bytes()),
                        );
                    }
                }
                return empty_response(StatusCode::NOT_FOUND);
            }
        }

        let log_meta = logging.then(|| {
            (
                request.method().clone(),
                Box::<str>::from(request.uri().path()),
            )
        });

        let (response, host_arc, host_metrics) = self.dispatch(request, peer, host, logging).await;

        if let Some(started) = started {
            let status = response.status().as_u16();
            let duration_ns = started.elapsed().as_nanos() as u64;
            if self.shared.metrics_enabled {
                self.shared
                    .metrics
                    .record_request(host_metrics.as_deref(), status, duration_ns);
            }
            if let Some((method, path)) = log_meta {
                if self.shared.access_log.should_log(status) {
                    self.shared.access_log.record(AccessRecord {
                        host: host_arc.unwrap_or_else(|| Arc::from(host)),
                        path,
                        method,
                        client_ip: peer.address,
                        status,
                        duration_ns,
                    });
                }
            }
        }
        response
    }

    async fn dispatch(
        &self,
        request: Request<Incoming>,
        peer: &Peer,
        host: &str,
        logging: bool,
    ) -> (
        Response<EdgeBody>,
        Option<Arc<str>>,
        Option<Arc<HostMetrics>>,
    ) {
        let Ok(path) = normalize_path(request.uri().path()) else {
            return (empty_response(StatusCode::BAD_REQUEST), None, None);
        };
        let Some(matched_path) = routing_path(&path) else {
            return (empty_response(StatusCode::BAD_REQUEST), None, None);
        };

        let https = peer.server_name.is_some();
        let need_host_arc = logging || self.shared.cache.is_some();
        let need_metrics = self.shared.metrics_enabled;
        let matched = {
            let snapshot = self.load_snapshot();
            let Some(routes) = snapshot.hosts.get(host) else {
                return (empty_response(StatusCode::NOT_FOUND), None, None);
            };
            let list = if https {
                &routes.https_routes
            } else {
                &routes.http_routes
            };
            let Some(route) = list
                .iter()
                .find(|route| matched_path.starts_with(route.prefix.as_ref()))
            else {
                return (
                    empty_response(StatusCode::NOT_FOUND),
                    need_host_arc.then(|| routes.host_name.clone()),
                    need_metrics.then(|| routes.metrics.clone()),
                );
            };

            // Fast-path in-process GCRA rate limiting (~40ns, zero network hop, bounded RAM).
            if route.apply_rate_limits && !snapshot.rate_limits.is_empty() {
                if let Err(retry_after) = self.shared.rate_limiter.check(
                    &snapshot.rate_limits,
                    host,
                    &matched_path,
                    request.method(),
                    peer.address,
                    request.headers(),
                ) {
                    self.shared
                        .metrics
                        .rate_limited
                        .fetch_add(1, Ordering::Relaxed);
                    let mut resp = empty_response(StatusCode::TOO_MANY_REQUESTS);
                    let mut buf = itoa::Buffer::new();
                    if let Ok(val) = HeaderValue::from_str(buf.format(retry_after)) {
                        resp.headers_mut().insert(header::RETRY_AFTER, val);
                    }
                    return (
                        resp,
                        need_host_arc.then(|| routes.host_name.clone()),
                        need_metrics.then(|| routes.metrics.clone()),
                    );
                }
            }

            // Short-circuit Access bypass paths in-process without an HTTP gate hop.
            let bypass = !route.access_bypass_paths.is_empty()
                && access_path_bypasses(&path, &route.access_bypass_paths)
                && (path.as_ref() == matched_path.as_ref()
                    || access_path_bypasses(&matched_path, &route.access_bypass_paths));
            let gate = (route.access_gate && !bypass)
                .then(|| snapshot.gate.as_ref().expect("validated gate").clone());
            (
                need_host_arc.then(|| routes.host_name.clone()),
                routes.host_header.clone(),
                need_metrics.then(|| routes.metrics.clone()),
                Arc::clone(route),
                gate,
            )
        };
        let (host_name, host_header, host_metrics, route, gate) = matched;

        if !https && route.tls != TlsMode::None {
            let Some(pq) = request.uri().path_and_query() else {
                return (
                    empty_response(StatusCode::BAD_REQUEST),
                    host_name,
                    host_metrics,
                );
            };
            let Ok(location) = HeaderValue::from_str(&format!("https://{host}{pq}")) else {
                return (
                    empty_response(StatusCode::BAD_REQUEST),
                    host_name,
                    host_metrics,
                );
            };
            return (redirect_response(location), host_name, host_metrics);
        }

        let grpc = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("application/grpc"))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['+', ';']));

        let uri = if grpc {
            let Ok(uri) = upstream_uri(&route.upstream, request.uri(), &path) else {
                return (
                    empty_response(StatusCode::BAD_REQUEST),
                    host_name,
                    host_metrics,
                );
            };
            uri
        } else {
            let Ok(uri) = origin_uri(request.uri(), &path) else {
                return (
                    empty_response(StatusCode::BAD_REQUEST),
                    host_name,
                    host_metrics,
                );
            };
            uri
        };

        let response = self
            .forward(
                request.map(EdgeBody::incoming),
                &route,
                gate.as_ref(),
                uri,
                grpc,
                peer,
                host_name.as_ref(),
                &host_header,
            )
            .await;
        (response, host_name, host_metrics)
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward(
        &self,
        mut request: Request<EdgeBody>,
        route: &Route,
        gate: Option<&GateTarget>,
        uri: Uri,
        grpc: bool,
        peer: &Peer,
        host_name: Option<&Arc<str>>,
        host_header: &HeaderValue,
    ) -> Response<EdgeBody> {
        let websocket = is_websocket(request.headers()).then(|| hyper::upgrade::on(&mut request));
        clean_request_headers(request.headers_mut(), host_header, peer);
        if let Some(gate) = gate {
            let decision = self
                .authorize(
                    gate,
                    request.headers(),
                    request.method(),
                    &uri,
                    host_header,
                    peer,
                )
                .await;
            if !decision.status().is_success() {
                self.shared
                    .metrics
                    .gate_denied
                    .fetch_add(1, Ordering::Relaxed);
                return decision;
            }
            for name in &IDENTITY_HEADER_NAMES {
                if let Some(value) = decision.headers().get(name) {
                    request.headers_mut().insert(name.clone(), value.clone());
                }
            }
        }
        if let Some((user, hash)) = &route.basic_auth {
            if let Err(status) = self.basic_auth(request.headers(), user, hash).await {
                let mut response = empty_response(status);
                if status == StatusCode::UNAUTHORIZED {
                    response.headers_mut().insert(
                        header::WWW_AUTHENTICATE,
                        HeaderValue::from_static("Basic realm=\"dymini-edge\""),
                    );
                }
                return response;
            }
        }
        if websocket.is_some() {
            set_websocket_headers(request.headers_mut());
        }
        *request.uri_mut() = uri;

        if grpc {
            request
                .headers_mut()
                .insert(header::TE, HeaderValue::from_static("trailers"));
            let Ok(mut response) = self.pool.send_http2(&route.target, request).await else {
                return empty_response(StatusCode::BAD_GATEWAY);
            };
            remove_hop_headers(response.headers_mut());
            return response.map(EdgeBody::incoming);
        }

        // Zero-hop in-process L1 HTTP cache (when --cache-rules is configured).
        let mut target = &route.target;
        let mut cache_bypass = None;
        if let (Some(cache), Some(host_name)) = (self.shared.cache.as_deref(), host_name) {
            if let Some(plan) = cache.plan(
                host_name,
                request.method().as_str(),
                request.uri().path(),
                request.uri().query(),
                request.headers(),
                websocket.is_some(),
            ) {
                match plan {
                    CachePlan::Bypass { compiled, site_idx } => {
                        cache_bypass = Some((compiled, site_idx));
                    }
                    CachePlan::Lookup {
                        compiled,
                        site_idx,
                        policy_idx,
                        rule_idx,
                        key,
                        encoding,
                        max_store_bytes,
                    } => {
                        return self
                            .serve_cached(
                                cache,
                                request,
                                host_name,
                                compiled.target(site_idx),
                                key,
                                encoding,
                                max_store_bytes,
                                compiled.rule(policy_idx, rule_idx),
                            )
                            .await;
                    }
                }
            }
        }
        let mark_bypass = cache_bypass.is_some();
        if let Some((compiled, site_idx)) = cache_bypass.as_ref() {
            target = compiled.target(*site_idx);
        }

        let Ok(mut response) = self
            .pool
            .send_http1(target, request, websocket.is_some())
            .await
        else {
            return empty_response(StatusCode::BAD_GATEWAY);
        };
        let switched = response.status() == StatusCode::SWITCHING_PROTOCOLS;
        let upstream = (switched && is_websocket(response.headers()))
            .then(|| hyper::upgrade::on(&mut response));
        remove_hop_headers(response.headers_mut());
        if mark_bypass && !switched {
            set_x_cache(response.headers_mut(), "BYPASS");
        }
        if switched {
            let (Some(downstream), Some(upstream)) = (websocket, upstream) else {
                return empty_response(StatusCode::BAD_GATEWAY);
            };
            set_websocket_headers(response.headers_mut());
            let connection_slot = peer.connection_slot.clone();
            tokio::spawn(async move {
                let _connection_slot = connection_slot;
                if let Ok((downstream, upstream)) = tokio::try_join!(downstream, upstream) {
                    let _ = tokio::io::copy_bidirectional_with_sizes(
                        &mut TokioIo::new(downstream),
                        &mut TokioIo::new(upstream),
                        WS_RELAY_BUF_BYTES,
                        WS_RELAY_BUF_BYTES,
                    )
                    .await;
                }
            });
        }
        response
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_cached(
        &self,
        cache: &EdgeCache,
        mut request: Request<EdgeBody>,
        host_name: &Arc<str>,
        origin: &crate::dns::UpstreamTarget,
        key: String,
        encoding: &'static str,
        max_store_bytes: usize,
        rule: &dymini_panel_core::CacheRule,
    ) -> Response<EdgeBody> {
        let stale = match cache.lookup(host_name, encoding, &key) {
            LookupResult::Hit(obj) => {
                self.shared
                    .metrics
                    .cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                return obj.to_response("HIT", Instant::now());
            }
            LookupResult::Stale(obj) => Some(obj),
            LookupResult::Miss => None,
        };
        let normalized_path = request.uri().path().to_owned();

        // Normalize Accept-Encoding sent to origin so cached encodings match the key.
        match encoding {
            "identity" => {
                request.headers_mut().remove(header::ACCEPT_ENCODING);
            }
            "br" => {
                request
                    .headers_mut()
                    .insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br"));
            }
            "gzip" => {
                request
                    .headers_mut()
                    .insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
            }
            other => {
                if let Ok(val) = HeaderValue::from_str(other) {
                    request.headers_mut().insert(header::ACCEPT_ENCODING, val);
                }
            }
        }

        let mut response = match self.pool.send_http1(origin, request, false).await {
            Ok(resp) => resp,
            Err(_) => {
                let now = Instant::now();
                if let Some(obj) = stale.as_ref().filter(|o| now < o.stale_error_until) {
                    self.shared
                        .metrics
                        .cache_hits
                        .fetch_add(1, Ordering::Relaxed);
                    return obj.to_response("STALE", now);
                }
                return empty_response(StatusCode::BAD_GATEWAY);
            }
        };
        remove_hop_headers(response.headers_mut());

        if response.status().is_server_error() {
            let now = Instant::now();
            if let Some(obj) = stale.as_ref().filter(|o| now < o.stale_error_until) {
                self.shared
                    .metrics
                    .cache_hits
                    .fetch_add(1, Ordering::Relaxed);
                return obj.to_response("STALE", now);
            }
        }

        self.shared
            .metrics
            .cache_misses
            .fetch_add(1, Ordering::Relaxed);
        let miss_label = if stale.is_some() { "EXPIRED" } else { "MISS" };

        let Some(freshness) = response_freshness(
            rule,
            &normalized_path,
            response.status(),
            response.headers(),
        ) else {
            set_x_cache(response.headers_mut(), miss_label);
            return response;
        };

        let too_large = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            .is_some_and(|len| len > max_store_bytes);
        if too_large {
            set_x_cache(response.headers_mut(), miss_label);
            return response;
        }

        let (mut parts, mut body) = response.into_parts();
        let mut chunks: Vec<Bytes> = Vec::with_capacity(2);
        let mut total_len = 0usize;
        let mut overflowed = false;
        let mut had_trailers = false;

        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else {
                let now = Instant::now();
                if let Some(obj) = stale.as_ref().filter(|o| now < o.stale_error_until) {
                    self.shared
                        .metrics
                        .cache_hits
                        .fetch_add(1, Ordering::Relaxed);
                    return obj.to_response("STALE", now);
                }
                return empty_response(StatusCode::BAD_GATEWAY);
            };
            match frame.into_data() {
                Ok(data) => {
                    if !data.is_empty() {
                        total_len = total_len.saturating_add(data.len());
                        chunks.push(data);
                        if total_len > max_store_bytes {
                            overflowed = true;
                            break;
                        }
                    }
                }
                Err(_) => {
                    had_trailers = true;
                    break;
                }
            }
        }

        if overflowed || had_trailers {
            set_x_cache(&mut parts.headers, miss_label);
            return Response::from_parts(parts, EdgeBody::prefixed(chunks, body));
        }

        let coalesced = coalesce_chunks(chunks, total_len);
        cache.store(
            host_name.clone(),
            encoding,
            key,
            parts.status,
            &parts.headers,
            coalesced.clone(),
            freshness,
        );
        set_x_cache(&mut parts.headers, miss_label);
        Response::from_parts(parts, EdgeBody::from_bytes(coalesced))
    }

    /// Forward only the minimal headers inspected by the panel Access gate
    /// instead of cloning the visitor's entire `HeaderMap`.
    async fn authorize(
        &self,
        gate: &GateTarget,
        request_headers: &HeaderMap,
        method: &Method,
        upstream: &Uri,
        host_header: &HeaderValue,
        peer: &Peer,
    ) -> Response<EdgeBody> {
        let mut call = Request::new(EdgeBody::empty());
        *call.uri_mut() = gate.uri.clone();
        let headers = call.headers_mut();
        headers.insert(header::HOST, gate.upstream.host_header.clone());
        headers.insert(HEADER_X_FORWARDED_HOST, host_header.clone());
        headers.insert(HEADER_X_FORWARDED_FOR, peer.ip_header.clone());
        headers.insert(HEADER_X_FORWARDED_PROTO, peer.proto_header.clone());
        headers.insert(
            HEADER_X_FORWARDED_URI,
            HeaderValue::from_str(upstream.path_and_query().expect("origin URI").as_str())
                .expect("valid URI header"),
        );
        headers.insert(
            HEADER_X_FORWARDED_METHOD,
            HeaderValue::from_str(method.as_str()).expect("valid method"),
        );
        for cookie in request_headers.get_all(header::COOKIE) {
            headers.append(header::COOKIE, cookie.clone());
        }
        if let Some(auth) = request_headers.get(header::AUTHORIZATION) {
            headers.insert(header::AUTHORIZATION, auth.clone());
        }
        match tokio::time::timeout(
            Duration::from_secs(10),
            self.pool.send_http1(&gate.upstream, call, false),
        )
        .await
        {
            Ok(Ok(mut response)) => {
                remove_hop_headers(response.headers_mut());
                response
            }
            _ => empty_response(StatusCode::BAD_GATEWAY),
        }
    }

    async fn basic_auth(
        &self,
        headers: &HeaderMap,
        user: &str,
        hash: &Arc<str>,
    ) -> Result<(), StatusCode> {
        let unauthorized = StatusCode::UNAUTHORIZED;
        let value = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, value)| scheme.eq_ignore_ascii_case("basic") && value.len() <= 4096)
            .and_then(|(_, value)| base64::engine::general_purpose::STANDARD.decode(value).ok())
            .ok_or(unauthorized)?;
        let index = value
            .iter()
            .position(|&byte| byte == b':')
            .ok_or(unauthorized)?;
        if value[..index] != *user.as_bytes() {
            return Err(unauthorized);
        }
        let password = &value[index + 1..];
        let digest = self.shared.auth_cache.digest(hash, user, password);
        if self.shared.auth_cache.contains(&digest) {
            return Ok(());
        }
        let permit = Arc::clone(&self.shared.auth_slots)
            .try_acquire_owned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let hash = Arc::clone(hash);
        let valid = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            bcrypt::verify(&value[index + 1..], &hash).unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if valid {
            self.shared.auth_cache.insert(digest);
            Ok(())
        } else {
            Err(unauthorized)
        }
    }
}

#[inline]
fn request_host<'a>(
    request: &Request<Incoming>,
    tls_sni: Option<&'a str>,
    buf: &'a mut [u8; 253],
) -> Option<&'a str> {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let field = hosts.next();
    if hosts.next().is_some() {
        return None;
    }
    let field_str = match field {
        Some(value) => Some(value.to_str().ok()?),
        None => None,
    };

    let raw = match request.uri().authority() {
        Some(authority) if request.version() == http::Version::HTTP_2 => {
            if let Some(host_hdr) = field_str {
                if !host_hdr.eq_ignore_ascii_case(authority.as_str()) {
                    return None;
                }
            }
            authority.as_str()
        }
        Some(_) => return None,
        None => field_str?,
    };

    if let Some(sni) = tls_sni {
        if raw.eq_ignore_ascii_case(sni) {
            return Some(sni);
        }
        if let Some((h, port)) = raw.split_once(':') {
            if !port.is_empty()
                && port.len() <= 5
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok()
                && h.trim_end_matches('.').eq_ignore_ascii_case(sni)
            {
                return Some(sni);
            }
        }
    }

    parse_host_into(raw, buf)
}

#[inline]
fn clean_request_headers(headers: &mut HeaderMap, host_header: &HeaderValue, peer: &Peer) {
    remove_hop_headers(headers);
    for name in &IDENTITY_HEADER_NAMES {
        headers.remove(name);
    }
    for name in &FORWARDED_STRIP_HEADERS {
        headers.remove(name);
    }
    headers.insert(HEADER_X_FORWARDED_FOR, peer.ip_header.clone());
    headers.insert(HEADER_X_REAL_IP, peer.ip_header.clone());
    headers.insert(header::HOST, host_header.clone());
    headers.insert(HEADER_X_FORWARDED_HOST, host_header.clone());
    headers.insert(HEADER_X_FORWARDED_PROTO, peer.proto_header.clone());
    headers.insert(HEADER_X_FORWARDED_PORT, peer.port_header.clone());
}
