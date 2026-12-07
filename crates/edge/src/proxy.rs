use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};
use base64::Engine;
use bytes::Bytes;
use dymini_panel_core::TlsMode;
use dymini_panel_edge::auth_cache::BasicAuthCache;
use dymini_panel_edge::http::{
    is_websocket, normalize_path, origin_uri, parse_host_into, remove_hop_headers, routing_path,
    set_websocket_headers, upstream_uri, FORWARDED_STRIP_HEADERS, HEADER_X_FORWARDED_FOR,
    HEADER_X_FORWARDED_HOST, HEADER_X_FORWARDED_METHOD, HEADER_X_FORWARDED_PORT,
    HEADER_X_FORWARDED_PROTO, HEADER_X_FORWARDED_URI, HEADER_X_REAL_IP, IDENTITY_HEADER_NAMES,
};
use http::header::{self, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::access_log::{AccessLogger, AccessRecord};
use crate::body::{bytes_response, empty_response, redirect_response, EdgeBody};
use crate::config::{GateTarget, Route, Snapshot};
use crate::pool::UpstreamPool;

const WS_RELAY_BUF_BYTES: usize = 32 * 1024;

pub struct Proxy {
    pub routes: ArcSwap<Snapshot>,
    pub challenge: ArcSwapOption<crate::acme::Challenge>,
    pub access_log: AccessLogger,
    pool: Arc<UpstreamPool>,
    auth_slots: Arc<Semaphore>,
    auth_cache: BasicAuthCache,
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
    pub fn new(snapshot: Snapshot, access_log: AccessLogger) -> Self {
        Self {
            routes: ArcSwap::from_pointee(snapshot),
            challenge: ArcSwapOption::empty(),
            access_log,
            pool: Arc::new(UpstreamPool::new()),
            auth_slots: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(1, |cpus| cpus.get().clamp(1, 8)),
            )),
            auth_cache: BasicAuthCache::default(),
        }
    }

    pub async fn serve(&self, request: Request<Incoming>, peer: &Peer) -> Response<EdgeBody> {
        let logging = self.access_log.is_enabled();
        let started = logging.then(Instant::now);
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
                if let Some(challenge) = self.challenge.load().as_ref() {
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

        let (response, host_arc) = self.dispatch(request, peer, host).await;

        if let (Some(started), Some((method, path))) = (started, log_meta) {
            let status = response.status().as_u16();
            if self.access_log.should_log(status) {
                self.access_log.record(AccessRecord {
                    host: host_arc.unwrap_or_else(|| Arc::from(host)),
                    path,
                    method,
                    client_ip: peer.address,
                    status,
                    duration_ns: started.elapsed().as_nanos() as u64,
                });
            }
        }
        response
    }

    async fn dispatch(
        &self,
        request: Request<Incoming>,
        peer: &Peer,
        host: &str,
    ) -> (Response<EdgeBody>, Option<Arc<str>>) {
        let Ok(path) = normalize_path(request.uri().path()) else {
            return (empty_response(StatusCode::BAD_REQUEST), None);
        };
        let Some(matched_path) = routing_path(&path) else {
            return (empty_response(StatusCode::BAD_REQUEST), None);
        };

        let https = peer.server_name.is_some();
        let matched = {
            let snapshot = self.routes.load();
            let Some(routes) = snapshot.hosts.get(host) else {
                return (empty_response(StatusCode::NOT_FOUND), None);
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
                    Some(routes.host_name.clone()),
                );
            };
            let gate = route
                .gate
                .then(|| snapshot.gate.as_ref().expect("validated gate").clone());
            (
                routes.host_name.clone(),
                routes.host_header.clone(),
                route.clone(),
                gate,
            )
        };
        let (host_name, host_header, route, gate) = matched;

        if !https && route.tls != TlsMode::None {
            let Some(pq) = request.uri().path_and_query() else {
                return (empty_response(StatusCode::BAD_REQUEST), Some(host_name));
            };
            let Ok(location) = HeaderValue::from_str(&format!("https://{host}{pq}")) else {
                return (empty_response(StatusCode::BAD_REQUEST), Some(host_name));
            };
            return (redirect_response(location), Some(host_name));
        }

        let grpc = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("application/grpc"))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['+', ';']));

        // Zero-allocation origin-form URI for HTTP/1.1 upstreams; full URI only for HTTP/2 (gRPC).
        let uri = if grpc {
            let Ok(uri) = upstream_uri(&route.upstream, request.uri(), &path) else {
                return (empty_response(StatusCode::BAD_REQUEST), Some(host_name));
            };
            uri
        } else {
            let Ok(uri) = origin_uri(request.uri(), &path) else {
                return (empty_response(StatusCode::BAD_REQUEST), Some(host_name));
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
                &host_header,
            )
            .await;
        (response, Some(host_name))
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
        host_header: &HeaderValue,
    ) -> Response<EdgeBody> {
        let websocket = is_websocket(request.headers()).then(|| hyper::upgrade::on(&mut request));
        clean_request_headers(request.headers_mut(), host_header, peer);
        if let Some(gate) = gate {
            let decision = self
                .authorize(gate, request.headers(), request.method(), &uri)
                .await;
            if !decision.status().is_success() {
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

        let Ok(mut response) = self
            .pool
            .send_http1(&route.target, request, websocket.is_some())
            .await
        else {
            return empty_response(StatusCode::BAD_GATEWAY);
        };
        let switched = response.status() == StatusCode::SWITCHING_PROTOCOLS;
        let upstream = (switched && is_websocket(response.headers()))
            .then(|| hyper::upgrade::on(&mut response));
        remove_hop_headers(response.headers_mut());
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

    async fn authorize(
        &self,
        gate: &GateTarget,
        request_headers: &HeaderMap,
        method: &Method,
        upstream: &Uri,
    ) -> Response<EdgeBody> {
        let mut call = Request::new(EdgeBody::empty());
        *call.uri_mut() = gate.uri.clone();
        let headers = call.headers_mut();
        *headers = request_headers.clone();
        headers.insert(header::HOST, gate.upstream.host_header.clone());
        headers.remove(header::CONTENT_LENGTH);
        headers.remove(header::EXPECT);
        headers.insert(
            HEADER_X_FORWARDED_URI,
            HeaderValue::from_str(upstream.path_and_query().expect("origin URI").as_str())
                .expect("valid URI header"),
        );
        headers.insert(
            HEADER_X_FORWARDED_METHOD,
            HeaderValue::from_str(method.as_str()).expect("valid method"),
        );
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
        let digest = self.auth_cache.digest(hash, user, password);
        if self.auth_cache.contains(&digest) {
            return Ok(());
        }
        let permit = Arc::clone(&self.auth_slots)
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
            self.auth_cache.insert(digest);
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
