//! HTTP origin for managed cloudflared connectors on the Docker proxy network.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{self, HeaderValue};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, Method, StatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use dymini_panel_core::{EdgeGate, ProxyRoute};
use dymini_panel_edge::auth_cache::BasicAuthCache;
use dymini_panel_edge::http::{
    is_websocket, normalize_path, remove_hop_headers, routing_path, set_websocket_headers,
    upstream_uri, HEADER_CF_CONNECTING_IP, HEADER_FORWARDED, HEADER_X_FORWARDED_FOR,
    HEADER_X_FORWARDED_HOST, HEADER_X_FORWARDED_METHOD, HEADER_X_FORWARDED_PORT,
    HEADER_X_FORWARDED_PREFIX, HEADER_X_FORWARDED_PROTO, HEADER_X_FORWARDED_URI, HEADER_X_REAL_IP,
    IDENTITY_HEADER_NAMES,
};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::{logs::NewLog, AppState};

pub(crate) struct TunnelProxy {
    routes: RwLock<Routes>,
    client: Client<HttpConnector, Body>,
    auth_slots: Arc<Semaphore>,
    auth_cache: BasicAuthCache,
}

#[derive(Default)]
struct Routes {
    server_id: Option<Uuid>,
    hosts: HashMap<String, HostRoutes>,
}

#[derive(Default)]
struct HostRoutes {
    paths: Vec<Arc<Route>>,
    handoff: Option<Arc<Route>>,
}

const HEADER_PEER_HOP: &str = "x-dymini-peer-hop";

#[derive(Clone, Debug)]
pub(crate) struct PeerForwardRoute {
    pub host: String,
    pub path_prefix: String,
    pub authority: String,
}

struct Route {
    prefix: String,
    upstream: Authority,
    gate: bool,
    basic_auth: Option<(String, String)>,
    is_peer_forward: bool,
}

impl Default for TunnelProxy {
    fn default() -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(10)));
        connector.set_nodelay(true);
        connector.set_keepalive(Some(Duration::from_secs(60)));
        Self {
            routes: RwLock::default(),
            client: Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(Duration::from_secs(90))
                .pool_max_idle_per_host(256)
                .http1_writev(true)
                .build(connector),
            auth_slots: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(1, |cpus| cpus.get().clamp(1, 8)),
            )),
            auth_cache: BasicAuthCache::default(),
        }
    }
}

impl TunnelProxy {
    #[cfg(test)]
    pub(crate) fn publish(
        &self,
        server_id: Uuid,
        routes: &[ProxyRoute],
        gate: Option<&EdgeGate>,
        hosts: &[String],
    ) -> Result<(), dymini_panel_core::Error> {
        self.publish_with_peers(server_id, routes, gate, hosts, &[])
    }

    pub(crate) fn publish_with_peers(
        &self,
        server_id: Uuid,
        routes: &[ProxyRoute],
        gate: Option<&EdgeGate>,
        hosts: &[String],
        peer_forwards: &[PeerForwardRoute],
    ) -> Result<(), dymini_panel_core::Error> {
        let mut table = Routes {
            server_id: Some(server_id),
            ..Routes::default()
        };
        let hosts: HashSet<_> = hosts.iter().map(String::as_str).collect();
        for route in routes
            .iter()
            .filter(|route| hosts.contains(route.host.as_str()))
        {
            let host = table
                .hosts
                .entry(route.host.to_ascii_lowercase())
                .or_default();
            if route.access_handoff && host.handoff.is_none() {
                let gate = gate.ok_or_else(|| {
                    dymini_panel_core::Error::Validation(
                        "Access handoff requires the panel target".into(),
                    )
                })?;
                host.handoff = Some(Arc::new(Route {
                    prefix: "/_dymini_panel".into(),
                    upstream: authority(&gate.panel_container, gate.panel_port)?,
                    gate: false,
                    basic_auth: None,
                    is_peer_forward: false,
                }));
            }
            host.paths.push(Arc::new(Route {
                prefix: route.path_prefix.clone(),
                upstream: authority(&route.container, route.port)?,
                gate: route.gate,
                basic_auth: route
                    .basic_auth_user
                    .clone()
                    .zip(route.basic_auth_hash.clone()),
                is_peer_forward: false,
            }));
        }
        for peer in peer_forwards
            .iter()
            .filter(|peer| hosts.contains(peer.host.as_str()))
        {
            let Ok(upstream) = peer.authority.parse::<Authority>() else {
                continue;
            };
            let host = table
                .hosts
                .entry(peer.host.to_ascii_lowercase())
                .or_default();
            if host
                .paths
                .iter()
                .any(|existing| existing.prefix == peer.path_prefix)
            {
                continue;
            }
            host.paths.push(Arc::new(Route {
                prefix: peer.path_prefix.clone(),
                upstream,
                gate: false,
                basic_auth: None,
                is_peer_forward: true,
            }));
        }
        for host in table.hosts.values_mut() {
            host.paths
                .sort_by_key(|route| std::cmp::Reverse(route.prefix.len()));
        }
        *self.routes.write().expect("tunnel route table") = table;
        Ok(())
    }

    pub(crate) fn retain_hosts(&self, hosts: &[String]) {
        let hosts: HashSet<_> = hosts.iter().map(String::as_str).collect();
        self.routes
            .write()
            .expect("tunnel route table")
            .hosts
            .retain(|host, _| hosts.contains(host.as_str()));
    }

    fn lookup(&self, host: &str, path: &str) -> Option<(Arc<Route>, Option<Uuid>)> {
        let table = self.routes.read().expect("tunnel route table");
        let host = table.hosts.get(host)?;
        let route = host
            .handoff
            .iter()
            .chain(&host.paths)
            .find(|route| path.starts_with(&route.prefix))?;
        Some((Arc::clone(route), table.server_id))
    }
}

fn authority(host: &str, port: u16) -> Result<Authority, dymini_panel_core::Error> {
    format!("{host}:{port}")
        .parse()
        .map_err(|_| dymini_panel_core::Error::Validation("invalid tunnel upstream address".into()))
}

pub(crate) fn router(state: AppState) -> axum::Router {
    axum::Router::new().fallback(proxy).with_state(state)
}

async fn proxy(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let started = Instant::now();
    let peer = peer.ip().to_canonical();
    let trusted_peer = if state.config.trust_proxy {
        state.config.trusted_proxies.contains(peer)
    } else {
        private_peer(peer)
    };
    if !trusted_peer {
        return StatusCode::FORBIDDEN.into_response();
    }
    if request.method() == Method::CONNECT || request.uri().authority().is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(host) = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .map(|host| host.host().trim_end_matches('.').to_ascii_lowercase())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(path) = normalize_path(request.uri().path()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(routing_path) = routing_path(&path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some((route, server_id)) = state.tunnel_proxy.lookup(&host, &routing_path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let peer_hop = request
        .headers()
        .get(HEADER_PEER_HOP)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(0);
    if route.is_peer_forward && peer_hop >= 1 {
        return StatusCode::LOOP_DETECTED.into_response();
    }
    let Ok(upstream_uri) = upstream_uri(&route.upstream, request.uri(), &path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let client_ip = request
        .headers()
        .get("cf-connecting-ip")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<IpAddr>().ok())
        .unwrap_or(peer)
        .to_canonical();
    let routing_override = match routing_path {
        Cow::Owned(path) => Some(path),
        Cow::Borrowed(_) => None,
    };
    let method = request.method().clone();
    let response = forward(
        &state,
        &route,
        request,
        upstream_uri.clone(),
        &host,
        client_ip,
        routing_override.as_deref(),
    )
    .await;
    if let Ok(slot) = state.logs.sender().try_reserve_owned() {
        let status = response.status();
        let code = status.as_u16();
        let elapsed = started.elapsed().as_nanos() as u64;
        let path = upstream_uri.path();
        let (service_id, project_id) = crate::logs::collector::proxy_owner(&host).unzip();
        slot.send(NewLog {
            logged_at: chrono::Utc::now(),
            server_id,
            project_id,
            service_id,
            source: "proxy".into(),
            level: if status.is_server_error() {
                "error"
            } else if status.is_client_error() {
                "warn"
            } else {
                "info"
            }
            .into(),
            message: format!(
                "{method} {host}{path} → {code} ({} ms)",
                elapsed / 1_000_000
            ),
            http_status: Some(i32::from(code)),
            fields: serde_json::json!({
                "RequestHost": host, "RequestPath": path, "RequestMethod": method.as_str(),
                "ClientHost": client_ip, "DownstreamStatus": code, "Duration": elapsed,
            }),
        });
    }
    response
}

fn private_peer(peer: IpAddr) -> bool {
    match peer {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
    }
}

async fn forward(
    state: &AppState,
    route: &Route,
    mut request: Request,
    upstream_uri: Uri,
    host: &str,
    client_ip: IpAddr,
    routing_path: Option<&str>,
) -> Response {
    let upgrade = is_websocket(request.headers()).then(|| hyper::upgrade::on(&mut request));
    let mut request_headers = request.headers_mut();
    remove_hop_headers(request_headers);
    for name in &IDENTITY_HEADER_NAMES {
        request_headers.remove(name);
    }
    for name in [
        &HEADER_FORWARDED,
        &HEADER_X_FORWARDED_URI,
        &HEADER_X_FORWARDED_METHOD,
        &HEADER_X_FORWARDED_PREFIX,
    ] {
        request_headers.remove(name);
    }
    // Use only Cloudflare's client IP, or the connector's socket
    // address when Cloudflare omits it. Never accept a visitor's forwarded chain.
    let ip = HeaderValue::from_str(&client_ip.to_string()).expect("valid IP address");
    request_headers.insert(HEADER_CF_CONNECTING_IP, ip.clone());
    request_headers.insert(HEADER_X_FORWARDED_FOR, ip.clone());
    request_headers.insert(HEADER_X_REAL_IP, ip);
    let host = HeaderValue::from_str(host).expect("validated HTTP host");
    request_headers.insert(header::HOST, host.clone());
    request_headers.insert(HEADER_X_FORWARDED_HOST, host);
    request_headers.insert(HEADER_X_FORWARDED_PROTO, HeaderValue::from_static("https"));
    request_headers.insert(HEADER_X_FORWARDED_PORT, HeaderValue::from_static("443"));
    if route.is_peer_forward {
        request_headers.insert(HEADER_PEER_HOP, HeaderValue::from_static("1"));
    } else {
        request_headers.remove(HEADER_PEER_HOP);
    }

    if route.gate {
        let mut gate_headers = request_headers.clone();
        gate_headers.insert(
            HEADER_X_FORWARDED_URI,
            HeaderValue::from_str(upstream_uri.path_and_query().expect("origin URI").as_str())
                .expect("valid URI header"),
        );
        gate_headers.insert(
            HEADER_X_FORWARDED_METHOD,
            HeaderValue::from_str(request.method().as_str()).expect("valid method header"),
        );
        let decision =
            crate::routes::access::apply_edge_gate(state, &gate_headers, routing_path).await;
        if !decision.status().is_success() {
            return decision;
        }
        request_headers = request.headers_mut();
        for name in &IDENTITY_HEADER_NAMES {
            if let Some(value) = decision.headers().get(name) {
                request_headers.insert(name.clone(), value.clone());
            }
        }
    }
    if let Some((user, hash)) = &route.basic_auth {
        if let Err(status) = basic_auth(&state.tunnel_proxy, request.headers(), user, hash).await {
            let mut response = status.into_response();
            if status == StatusCode::UNAUTHORIZED {
                response.headers_mut().insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static("Basic realm=\"traefik\""),
                );
            }
            return response;
        }
    }

    if upgrade.is_some() {
        set_websocket_headers(request.headers_mut());
    }
    *request.uri_mut() = upstream_uri;
    *request.version_mut() = Version::HTTP_11;
    let mut response = match state.tunnel_proxy.client.request(request).await {
        Ok(response) => response,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let switched = response.status() == StatusCode::SWITCHING_PROTOCOLS;
    let upstream_upgrade = if switched && is_websocket(response.headers()) {
        Some(hyper::upgrade::on(&mut response))
    } else {
        None
    };
    remove_hop_headers(response.headers_mut());
    if switched {
        let (Some(downstream), Some(upstream)) = (upgrade, upstream_upgrade) else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        set_websocket_headers(response.headers_mut());
        tokio::spawn(async move {
            if let Ok((downstream, upstream)) = tokio::try_join!(downstream, upstream) {
                let _ = tokio::io::copy_bidirectional_with_sizes(
                    &mut TokioIo::new(downstream),
                    &mut TokioIo::new(upstream),
                    32 * 1024,
                    32 * 1024,
                )
                .await;
            }
        });
    }
    response.map(Body::new)
}

#[cfg(test)]
mod tests;

async fn basic_auth(
    proxy: &TunnelProxy,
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
    let password = &value[index + 1..];
    let digest = proxy.auth_cache.digest(hash, user, password);
    if proxy.auth_cache.contains(&digest) {
        return Ok(());
    }
    let permit = Arc::clone(&proxy.auth_slots)
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let hash = hash.to_owned();
    let valid = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        bcrypt::verify(&value[index + 1..], &hash).unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    if valid {
        proxy.auth_cache.insert(digest);
        Ok(())
    } else {
        Err(unauthorized)
    }
}
