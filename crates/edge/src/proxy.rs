use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};
use axum::body::Body;
use axum::http::header::{self, HeaderValue};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use dymini_panel_core::TlsMode;
use dymini_panel_edge::http::{
    is_websocket, normalize_path, remove_hop_headers, routing_path, set_websocket_headers,
    upstream_uri, IDENTITY_HEADERS,
};
use hyper::body::Incoming;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::config::{Route, Snapshot};

pub struct Proxy {
    pub routes: ArcSwap<Snapshot>,
    pub challenge: ArcSwapOption<crate::acme::Challenge>,
    client: Client<HttpConnector, Body>,
    grpc: Client<HttpConnector, Body>,
    auth_slots: Arc<Semaphore>,
}

#[derive(Clone)]
pub struct Peer {
    pub address: IpAddr,
    pub server_name: Option<Arc<str>>,
    pub connection_slot: Arc<OwnedSemaphorePermit>,
}

impl Proxy {
    pub fn new(snapshot: Snapshot) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(5)));
        connector.set_nodelay(true);
        Self {
            routes: ArcSwap::from_pointee(snapshot),
            challenge: ArcSwapOption::empty(),
            client: Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(Duration::from_secs(90))
                .pool_max_idle_per_host(64)
                .build(connector.clone()),
            grpc: Client::builder(TokioExecutor::new())
                .http2_only(true)
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(Duration::from_secs(90))
                .build(connector),
            auth_slots: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(1, |cpus| cpus.get().clamp(1, 8)),
            )),
        }
    }

    pub async fn serve(&self, request: Request<Incoming>, peer: &Peer) -> Response {
        let started = Instant::now();
        if request.method() == Method::CONNECT {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        let Some(host) = request_host(&request) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if let Some(sni) = &peer.server_name {
            if !sni.eq_ignore_ascii_case(&host) {
                return StatusCode::MISDIRECTED_REQUEST.into_response();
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
                        return challenge.value.clone().into_response();
                    }
                }
                return StatusCode::NOT_FOUND.into_response();
            }
        }
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        let response = self.dispatch(request, peer, &host).await;
        tracing::info!(
            target: "edge_access",
            RequestHost = host,
            RequestPath = path,
            RequestMethod = method.as_str(),
            ClientHost = %peer.address,
            DownstreamStatus = response.status().as_u16(),
            Duration = started.elapsed().as_nanos() as u64,
            "request"
        );
        response
    }

    async fn dispatch(&self, request: Request<Incoming>, peer: &Peer, host: &str) -> Response {
        let Ok(path) = normalize_path(request.uri().path()) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some(matched_path) = routing_path(&path) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let snapshot = self.routes.load_full();
        let Some(routes) = snapshot.hosts.get(host) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let https = peer.server_name.is_some();
        let Some(route) = routes.handoff.iter().chain(&routes.paths).find(|route| {
            matched_path.starts_with(&route.prefix)
                && if https {
                    routes.tunnel || route.tls != TlsMode::None
                } else {
                    !routes.tunnel && (route.tls == TlsMode::None || route.redirect)
                }
        }) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if !https && route.tls != TlsMode::None {
            let Some(path) = request.uri().path_and_query() else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let Ok(location) = HeaderValue::from_str(&format!("https://{host}{path}")) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            return (
                StatusCode::PERMANENT_REDIRECT,
                [(header::LOCATION, location)],
            )
                .into_response();
        }
        let Ok(uri) = upstream_uri(&route.upstream, request.uri(), &path) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        self.forward(request.map(Body::new), &snapshot, route, uri, peer, host)
            .await
    }

    async fn forward(
        &self,
        mut request: Request<Body>,
        snapshot: &Snapshot,
        route: &Route,
        uri: Uri,
        peer: &Peer,
        host: &str,
    ) -> Response {
        let websocket = is_websocket(request.headers()).then(|| hyper::upgrade::on(&mut request));
        let grpc = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("application/grpc"))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['+', ';']));
        clean_request_headers(request.headers_mut(), host, peer);
        if route.gate {
            let gate = snapshot.gate.as_ref().expect("validated gate");
            let decision = self
                .authorize(gate, request.headers(), request.method(), &uri)
                .await;
            if !decision.status().is_success() {
                return decision;
            }
            for name in IDENTITY_HEADERS {
                if let Some(value) = decision.headers().get(name) {
                    request.headers_mut().insert(name, value.clone());
                }
            }
        }
        if let Some((user, hash)) = &route.basic_auth {
            if let Err(status) = self.basic_auth(request.headers(), user, hash).await {
                let mut response = status.into_response();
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
        let client = if grpc {
            request
                .headers_mut()
                .insert(header::TE, HeaderValue::from_static("trailers"));
            *request.version_mut() = Version::HTTP_2;
            &self.grpc
        } else {
            *request.version_mut() = Version::HTTP_11;
            &self.client
        };
        let Ok(mut response) = client.request(request).await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let switched = response.status() == StatusCode::SWITCHING_PROTOCOLS;
        let upstream = (switched && is_websocket(response.headers()))
            .then(|| hyper::upgrade::on(&mut response));
        remove_hop_headers(response.headers_mut());
        if switched {
            let (Some(downstream), Some(upstream)) = (websocket, upstream) else {
                return StatusCode::BAD_GATEWAY.into_response();
            };
            set_websocket_headers(response.headers_mut());
            let connection_slot = peer.connection_slot.clone();
            tokio::spawn(async move {
                let _connection_slot = connection_slot;
                if let Ok((downstream, upstream)) = tokio::try_join!(downstream, upstream) {
                    let _ = tokio::io::copy_bidirectional(
                        &mut TokioIo::new(downstream),
                        &mut TokioIo::new(upstream),
                    )
                    .await;
                }
            });
        }
        response.map(Body::new)
    }

    async fn authorize(
        &self,
        gate: &Uri,
        request_headers: &HeaderMap,
        method: &Method,
        upstream: &Uri,
    ) -> Response {
        let mut call = Request::new(Body::empty());
        *call.uri_mut() = gate.clone();
        let headers = call.headers_mut();
        *headers = request_headers.clone();
        headers.remove(header::HOST);
        headers.remove(header::CONTENT_LENGTH);
        headers.remove(header::EXPECT);
        headers.insert(
            "x-forwarded-uri",
            HeaderValue::from_str(upstream.path_and_query().expect("origin URI").as_str())
                .expect("valid URI header"),
        );
        headers.insert(
            "x-forwarded-method",
            HeaderValue::from_str(method.as_str()).expect("valid method"),
        );
        match tokio::time::timeout(Duration::from_secs(10), self.client.request(call)).await {
            Ok(Ok(mut response)) => {
                remove_hop_headers(response.headers_mut());
                response.map(Body::new)
            }
            _ => StatusCode::BAD_GATEWAY.into_response(),
        }
    }

    async fn basic_auth(
        &self,
        headers: &HeaderMap,
        user: &str,
        hash: &str,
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
        let permit = Arc::clone(&self.auth_slots)
            .try_acquire_owned()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let hash = hash.to_owned();
        let valid = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            bcrypt::verify(&value[index + 1..], &hash).unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        valid.then_some(()).ok_or(unauthorized)
    }
}

fn request_host(request: &Request<Incoming>) -> Option<String> {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let field = hosts
        .next()
        .map(|value| value.to_str().ok()?.parse::<Authority>().ok());
    if hosts.next().is_some() || matches!(field, Some(None)) {
        return None;
    }
    let field = field.flatten();
    let authority = match request.uri().authority() {
        Some(authority) if request.version() == Version::HTTP_2 => {
            if field
                .as_ref()
                .is_some_and(|host| !host.as_str().eq_ignore_ascii_case(authority.as_str()))
            {
                return None;
            }
            authority
        }
        Some(_) => return None,
        None => field.as_ref()?,
    };
    let host = authority.host().trim_end_matches('.');
    dymini_panel_core::validate_host(host).ok()?;
    Some(host.to_ascii_lowercase())
}

fn clean_request_headers(headers: &mut HeaderMap, host: &str, peer: &Peer) {
    remove_hop_headers(headers);
    for name in IDENTITY_HEADERS.into_iter().chain([
        "forwarded",
        "x-forwarded-uri",
        "x-forwarded-method",
        "x-forwarded-prefix",
        "x-forwarded-server",
        "cf-connecting-ip",
        "true-client-ip",
    ]) {
        headers.remove(name);
    }
    let ip = HeaderValue::from_str(&peer.address.to_string()).expect("valid IP");
    headers.insert("x-forwarded-for", ip.clone());
    headers.insert("x-real-ip", ip);
    let host = HeaderValue::from_str(host).expect("valid host");
    headers.insert(header::HOST, host.clone());
    headers.insert("x-forwarded-host", host);
    let (scheme, port) = if peer.server_name.is_some() {
        ("https", "443")
    } else {
        ("http", "80")
    };
    headers.insert("x-forwarded-proto", HeaderValue::from_static(scheme));
    headers.insert("x-forwarded-port", HeaderValue::from_static(port));
}
