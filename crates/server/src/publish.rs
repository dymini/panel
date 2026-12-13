//! Publish ingress routes, certificates and cache rules.

use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use dymini_panel_core::{
    render_dynamic_config_mixed, EdgeConfig, EdgeGate, NodeDriver, ProxyRoute, TlsMaterial,
    TlsMode, EDGE_ROUTES_FILE, TRAEFIK_CERT_DIR,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::ApiError;
use crate::routes::catalog::{bad, core_error};
use crate::state::AppState;
use crate::tunnel_proxy::PeerForwardRoute;

/// Bump the cluster-wide route generation so peer primary nodes reconcile their
/// local TunnelProxy, Traefik/Edge routes, certificates, and cache rules.
pub(crate) async fn bump_cluster_route_version(pool: &PgPool) -> Result<i64, ApiError> {
    sqlx::query_scalar(
        "UPDATE panel_settings SET cluster_route_version = cluster_route_version + 1 \
         WHERE id = TRUE RETURNING cluster_route_version",
    )
    .fetch_one(pool)
    .await
    .map_err(ApiError::database)
}

#[derive(sqlx::FromRow)]
struct RouteRow {
    id: Uuid,
    host: String,
    path_prefix: String,
    target_port: i32,
    https_redirect: bool,
    ssl_mode: String,
    basic_auth_user: Option<String>,
    basic_auth_hash: Option<String>,
    service_name: String,
    container_name: Option<String>,
    compose_service: Option<String>,
    stack_container: Option<String>,
    project: Option<String>,
    cache_enabled: bool,
    cache_policy_id: Option<Uuid>,
    access_enabled: bool,
}

struct PanelRoute {
    panel_domain: Option<String>,
    panel_ssl_mode: String,
    panel_certificate_id: Option<Uuid>,
}

struct CertBlob {
    id: Uuid,
    cert_pem_enc: Vec<u8>,
    key_pem_enc: Vec<u8>,
    chain_pem_enc: Option<Vec<u8>>,
}

/// Write a server's Traefik routes, certificates, and cache rules. Changes for a
/// remote server whose agent is offline are applied when it reconnects.
pub async fn publish_server(state: &AppState, server_id: Uuid) -> Result<bool, ApiError> {
    publish_server_with_dns(state, server_id, false, None).await
}

pub async fn publish_server_with_dns(
    state: &AppState,
    server_id: Uuid,
    overwrite_dns: bool,
    overwrite_host: Option<&str>,
) -> Result<bool, ApiError> {
    let result =
        publish_server_with_dns_inner(state, server_id, overwrite_dns, overwrite_host).await;
    crate::routes::plugins::access_publish_result(state, server_id, &result).await?;
    result
}

async fn publish_server_with_dns_inner(
    state: &AppState,
    server_id: Uuid,
    overwrite_dns: bool,
    overwrite_host: Option<&str>,
) -> Result<bool, ApiError> {
    let kind = sqlx::query_scalar!(r#"SELECT kind FROM servers WHERE id = $1"#, server_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(ApiError::database)?;
    let Some(kind) = kind else {
        return Err(crate::routes::catalog::not_found("server not found"));
    };
    let is_primary = crate::nodes::is_primary_kind(&kind);
    crate::routes::plugins::reconcile_access(state, server_id).await?;
    crate::domain_routing::reconcile(state, overwrite_dns, overwrite_host).await?;
    if is_primary && crate::cloudflare::tunnel_published(&state.pool).await {
        crate::cloudflare::sync_hostnames(state, overwrite_dns, overwrite_host).await?;
    }
    let applied = publish_server_routes(state, server_id, &kind, None).await?;
    if is_primary {
        let version = bump_cluster_route_version(&state.pool).await?;
        if crate::nodes::is_self_server(state, server_id).await? {
            state
                .cluster_route_version
                .store(version, std::sync::atomic::Ordering::Relaxed);
        }
    }
    Ok(applied)
}

pub(crate) async fn publish_server_routes(
    state: &AppState,
    server_id: Uuid,
    kind: &str,
    origin_hosts: Option<&[String]>,
) -> Result<bool, ApiError> {
    let is_primary = crate::nodes::is_primary_kind(kind);
    let driver: std::sync::Arc<dyn NodeDriver> = if is_primary {
        if crate::nodes::is_self_server(state, server_id).await? {
            state.local_driver.clone()
        } else {
            let _ = bump_cluster_route_version(&state.pool).await;
            tracing::info!(
                %server_id,
                "routing change stored; peer primary node reconciles it automatically"
            );
            return Ok(false);
        }
    } else if let Some(driver) = state.agents.driver(server_id) {
        driver
    } else {
        tracing::info!(%server_id, "routing change stored; the agent applies it when connected");
        return Ok(false);
    };
    let secret = crate::routes::access::gate_secret(state).await?;
    let (routes, note, sites, gate, rate_limits) = render_for_server(
        &state.pool,
        server_id,
        state.config.bind.port(),
        state.config.static_origin_port,
        &state.config.self_container,
        &secret,
    )
    .await?;
    let peer_forwards = if is_primary {
        peer_forward_routes(&state.pool, server_id).await?
    } else {
        Vec::new()
    };
    let budget_cap = crate::cache::memory_cap(&state.pool, &state.config.host_proc).await?;
    let cache_document = crate::cache::render_document(&state.pool, sites, budget_cap).await?;
    crate::cache::ensure_token(driver.as_ref()).await?;
    driver
        .write_file(
            dymini_panel_core::CACHE_RULES_FILE,
            &serde_json::to_vec_pretty(&cache_document).unwrap_or_default(),
        )
        .await
        .map_err(core_error)?;
    if let Some(hosts) = origin_hosts {
        state
            .tunnel_proxy
            .publish_with_peers(server_id, &routes, gate.as_ref(), hosts, &peer_forwards)
            .map_err(core_error)?;
        return Ok(true);
    }
    let materials = write_certificates(state, driver.as_ref()).await?;
    let tunnel_hosts = if is_primary && crate::cloudflare::tunnel_published(&state.pool).await {
        let mut hosts = crate::cloudflare::load(&state.pool).await?.published_hosts;
        hosts.extend(
            crate::cloudflare::wanted_hosts(&state.pool)
                .await?
                .0
                .into_iter()
                .map(|h| h.host),
        );
        hosts.sort();
        hosts.dedup();
        state
            .tunnel_proxy
            .publish_with_peers(server_id, &routes, gate.as_ref(), &hosts, &peer_forwards)
            .map_err(core_error)?;
        hosts
    } else {
        Vec::new()
    };
    let mut body = render_dynamic_config_mixed(&routes, &materials, gate.as_ref(), &tunnel_hosts)
        .map_err(core_error)?;
    if !note.is_empty() {
        let _ = write!(body, "\n# panel certificate {note}\n");
    }
    driver
        .write_file("traefik/dynamic/routes.yml", body.as_bytes())
        .await
        .map_err(core_error)?;
    let edge_config = EdgeConfig {
        routes,
        certificates: materials,
        gate,
        tunnel_hosts,
        rate_limits,
    };
    let bytes = serde_json::to_vec(&edge_config).map_err(|_| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "edge_configuration_error",
            "could not serialize Edge routes",
        )
    })?;
    driver
        .write_file(EDGE_ROUTES_FILE, &bytes)
        .await
        .map_err(core_error)?;
    Ok(true)
}

pub async fn publish_local(state: &AppState) -> Result<(), ApiError> {
    publish_local_with_dns(state, false, None).await
}

pub async fn publish_local_with_dns(
    state: &AppState,
    overwrite_dns: bool,
    overwrite_host: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(id) = local_server_id(state).await? {
        publish_server_with_dns(state, id, overwrite_dns, overwrite_host).await?;
    }
    Ok(())
}

pub(crate) async fn publish_local_routes(state: &AppState) -> Result<(), ApiError> {
    publish_local_routes_with_hosts(state, None).await
}

pub(crate) async fn stage_tunnel_routes(
    state: &AppState,
    hosts: &[String],
) -> Result<(), ApiError> {
    publish_local_routes_with_hosts(state, Some(hosts)).await
}

pub(crate) async fn restore_tunnel_routes(state: &AppState) -> Result<(), ApiError> {
    if crate::cloudflare::tunnel_published(&state.pool).await {
        let hosts = crate::cloudflare::load(&state.pool).await?.published_hosts;
        // Bootstrap from the persisted publication even if the Cloudflare API
        // or zone discovery is unavailable during the restart.
        stage_tunnel_routes(state, &hosts).await?;
    }
    Ok(())
}

async fn publish_local_routes_with_hosts(
    state: &AppState,
    origin_hosts: Option<&[String]>,
) -> Result<(), ApiError> {
    if let Some(id) = local_server_id(state).await? {
        let kind = crate::nodes::server_kind(state, id).await?;
        let result = async {
            crate::routes::plugins::reconcile_access(state, id).await?;
            publish_server_routes(state, id, &kind, origin_hosts).await
        }
        .await;
        crate::routes::plugins::access_publish_result(state, id, &result).await?;
        result?;
    }
    Ok(())
}

async fn local_server_id(state: &AppState) -> Result<Option<Uuid>, ApiError> {
    state.self_server_id().await.map_err(ApiError::database)
}

async fn peer_forward_routes(
    pool: &PgPool,
    self_server_id: Uuid,
) -> Result<Vec<PeerForwardRoute>, ApiError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT lower(d.host), d.path_prefix, sv.peer_url \
         FROM domains d \
         JOIN services s ON s.id = d.service_id \
         JOIN servers sv ON sv.id = s.server_id \
         WHERE d.routing_mode = 'cloudflare' \
           AND s.server_id <> $1 \
           AND NOT s.cluster_replicated \
           AND sv.kind IN ('local', 'primary') \
           AND sv.peer_url IS NOT NULL AND sv.peer_url <> '' \
         ORDER BY d.host, d.path_prefix",
    )
    .bind(self_server_id)
    .fetch_all(pool)
    .await
    .map_err(ApiError::database)?;
    let mut out = Vec::new();
    for (host, path_prefix, peer_url) in rows {
        let Ok(parsed) = url::Url::parse(&peer_url) else {
            continue;
        };
        if parsed.scheme() != "http" {
            continue;
        }
        let Some(peer_host) = parsed.host_str() else {
            continue;
        };
        let port = parsed
            .port()
            .unwrap_or(dymini_panel_core::TUNNEL_ORIGIN_PORT);
        let authority = if peer_host.contains(':') {
            format!("[{peer_host}]:{port}")
        } else {
            format!("{peer_host}:{port}")
        };
        out.push(PeerForwardRoute {
            host,
            path_prefix,
            authority,
        });
    }
    Ok(out)
}

pub async fn publish_for_service(state: &AppState, service_id: Uuid) -> Result<(), ApiError> {
    let server_id = sqlx::query_scalar!(
        r#"SELECT server_id FROM services WHERE id = $1"#,
        service_id
    )
    .fetch_optional(&state.pool)
    .await
    .map_err(ApiError::database)?;
    if let Some(server_id) = server_id {
        publish_server(state, server_id).await?;
    }
    Ok(())
}

async fn render_for_server(
    pool: &PgPool,
    server_id: Uuid,
    panel_port: u16,
    static_origin_port: u16,
    panel_container: &str,
    gate_secret: &str,
) -> Result<
    (
        Vec<ProxyRoute>,
        String,
        Vec<crate::cache::SiteSource>,
        Option<EdgeGate>,
        Vec<dymini_panel_core::RateRule>,
    ),
    ApiError,
> {
    let is_primary: bool =
        sqlx::query_scalar("SELECT kind IN ('local', 'primary') FROM servers WHERE id = $1")
            .bind(server_id)
            .fetch_one(pool)
            .await
            .map_err(ApiError::database)?;
    let rows: Vec<RouteRow> = sqlx::query_as(
        r#"
        SELECT d.id,
               d.host,
               d.path_prefix,
               d.target_port,
               d.https_redirect,
               d.ssl_mode,
               d.basic_auth_user,
               d.basic_auth_hash,
               s.name AS service_name,
               d.compose_service,
               s.spec -> 'containers' ->> d.compose_service AS stack_container,
               s.spec ->> 'project' AS project,
               d.cache_enabled,
               d.cache_policy_id,
               EXISTS (
                   SELECT 1 FROM access_policies ap
                   WHERE ap.service_id = s.id AND ap.enabled
               ) AS access_enabled,
               COALESCE(
                   (
                       SELECT snc.container_name
                       FROM service_node_containers snc
                       WHERE snc.service_id = s.id AND snc.server_id = $1 AND snc.state = 'running'
                       LIMIT 1
                   ),
                   (
                       SELECT sc.container_name
                       FROM service_containers sc
                       WHERE sc.service_id = s.id AND sc.state = 'running'
                       ORDER BY sc.generation DESC
                       LIMIT 1
                   )
               ) AS container_name
        FROM domains d
        JOIN services s ON s.id = d.service_id
        JOIN servers sv ON sv.id = s.server_id
        WHERE s.server_id = $1
           OR ($2 AND s.cluster_replicated AND sv.kind IN ('local', 'primary'))
        ORDER BY d.host, d.path_prefix
        "#,
    )
    .bind(server_id)
    .bind(is_primary)
    .fetch_all(pool)
    .await
    .map_err(ApiError::database)?;
    let global_limit = sqlx::query_scalar!(
        r#"
        SELECT EXISTS(
            SELECT 1 FROM rate_limit_rules
            WHERE enabled AND (host IS NULL OR host = '')
        ) AS "global!"
        "#
    )
    .fetch_one(pool)
    .await
    .map_err(ApiError::database)?;
    let limited_hosts = sqlx::query_scalar!(
        r#"
        SELECT host AS "host!"
        FROM rate_limit_rules
        WHERE enabled AND host IS NOT NULL AND host <> ''
        "#
    )
    .fetch_all(pool)
    .await
    .map_err(ApiError::database)?;
    let portal_host =
        sqlx::query_scalar!(r#"SELECT portal_host FROM access_settings WHERE id = TRUE"#)
            .fetch_one(pool)
            .await
            .map_err(ApiError::database)?;
    let bypass_rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT d.host, p.bypass_paths FROM access_policies p \
         JOIN domains d ON d.service_id = p.service_id \
         JOIN services s ON s.id = d.service_id \
         JOIN servers sv ON sv.id = s.server_id \
         WHERE (s.server_id = $1 OR ($2 AND s.cluster_replicated AND sv.kind IN ('local', 'primary'))) \
           AND p.enabled",
    )
    .bind(server_id)
    .bind(is_primary)
    .fetch_all(pool)
    .await
    .map_err(ApiError::database)?;
    let mut bypass_by_host: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for (host, paths) in bypass_rows {
        let entry = bypass_by_host.entry(host.to_ascii_lowercase()).or_default();
        for p in paths {
            if !entry.contains(&p) {
                entry.push(p);
            }
        }
    }
    #[derive(sqlx::FromRow)]
    struct PublishedRateRow {
        id: Uuid,
        host: Option<String>,
        path_prefix: String,
        methods: Vec<String>,
        limit_count: i32,
        window_secs: i32,
        burst: i32,
        key_kind: String,
        header_name: Option<String>,
    }
    let rate_rows: Vec<PublishedRateRow> = sqlx::query_as(
        "SELECT id, host, path_prefix, methods, limit_count, window_secs, burst, key_kind, header_name \
         FROM rate_limit_rules WHERE enabled ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .map_err(ApiError::database)?;
    let rate_limits: Vec<dymini_panel_core::RateRule> = rate_rows
        .into_iter()
        .map(|row| dymini_panel_core::RateRule {
            id: row.id.to_string(),
            host: row.host.unwrap_or_default(),
            path_prefix: row.path_prefix,
            methods: row.methods,
            limit: u32::try_from(row.limit_count).unwrap_or(1),
            window_secs: u32::try_from(row.window_secs).unwrap_or(60),
            burst: u32::try_from(row.burst).unwrap_or(0),
            key: if row.key_kind == "header" {
                dymini_panel_core::RateKey::Header
            } else {
                dymini_panel_core::RateKey::Ip
            },
            header_name: row.header_name.unwrap_or_default(),
        })
        .collect();
    let mut routes = Vec::new();
    let mut sites = Vec::new();
    for row in rows {
        let access = row.access_enabled;
        let cache = row.cache_enabled.then_some(row.cache_policy_id);
        let mut route = route_from_row(row)?;
        let portal = portal_host.as_deref() == Some(route.host.as_str());
        let limited = global_limit
            || limited_hosts
                .iter()
                .any(|item| item.eq_ignore_ascii_case(&route.host));
        route.access_handoff = access && !portal;
        route.gate = (access || limited) && !portal;
        route.access_required = Some(access && !portal);
        if access && !portal {
            if let Some(paths) = bypass_by_host.get(&route.host.to_ascii_lowercase()) {
                route.access_bypass_paths = paths.clone();
            }
        }
        if let Some(policy_id) = cache {
            sites.push(crate::cache::SiteSource {
                host: route.host.clone(),
                path_prefix: route.path_prefix.clone(),
                upstream: format!("{}:{}", route.container, route.port),
                policy_id,
            });
            route.container = dymini_panel_core::CACHE_CONTAINER.into();
            route.port = dymini_panel_core::CACHE_PORT;
        }
        routes.push(route);
    }
    let local = is_primary;
    if local {
        let hosts: Vec<(Uuid, String, String)> =
            sqlx::query_as("SELECT id, host, ssl_mode FROM static_page_hosts ORDER BY host")
                .fetch_all(pool)
                .await
                .map_err(ApiError::database)?;
        for (id, host, ssl_mode) in hosts {
            let limited =
                global_limit || limited_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host));
            routes.push(ProxyRoute {
                name: format!("static{}", id.simple()),
                host,
                path_prefix: "/".into(),
                container: panel_container.into(),
                port: static_origin_port,
                https_redirect: ssl_mode != "none",
                tls: tls_mode(&ssl_mode)?,
                basic_auth_user: None,
                basic_auth_hash: None,
                gate: limited,
                access_handoff: false,
                access_required: Some(false),
                access_bypass_paths: Vec::new(),
            });
        }
    }
    let panel = sqlx::query_as!(
        PanelRoute,
        r#"
        SELECT panel_domain, panel_ssl_mode, panel_certificate_id
        FROM panel_settings
        WHERE id = TRUE
        "#
    )
    .fetch_one(pool)
    .await
    .map_err(ApiError::database)?;
    let note = panel
        .panel_certificate_id
        .map(|id| id.to_string())
        .unwrap_or_default();
    if let Some(host) = panel.panel_domain.filter(|host| !host.is_empty()) {
        if local {
            routes.push(ProxyRoute {
                name: "panel".into(),
                host: host.clone(),
                path_prefix: "/".into(),
                container: panel_container.into(),
                port: panel_port,
                https_redirect: panel.panel_ssl_mode != "none",
                tls: tls_mode(&panel.panel_ssl_mode)?,
                basic_auth_user: None,
                basic_auth_hash: None,
                gate: false,
                access_handoff: false,
                access_required: Some(false),
                access_bypass_paths: Vec::new(),
            });
            for route in &mut routes {
                if route.host == host {
                    route.gate = false;
                    route.access_handoff = false;
                    route.access_required = Some(false);
                    route.access_bypass_paths.clear();
                }
            }
        }
    }
    if let Some(host) = portal_host.filter(|host| !host.is_empty()) {
        if !routes.iter().any(|route| route.host == host) {
            routes.push(ProxyRoute {
                name: "access".into(),
                host,
                path_prefix: "/".into(),
                container: panel_container.into(),
                port: panel_port,
                https_redirect: true,
                tls: TlsMode::LetsEncrypt,
                basic_auth_user: None,
                basic_auth_hash: None,
                gate: false,
                access_handoff: false,
                access_required: Some(false),
                access_bypass_paths: Vec::new(),
            });
        }
    }
    let gate = routes
        .iter()
        .any(|route| route.gate || route.access_handoff)
        .then(|| EdgeGate {
            secret: gate_secret.to_owned(),
            panel_container: panel_container.to_owned(),
            panel_port,
        });
    Ok((routes, note, sites, gate, rate_limits))
}

fn route_from_row(row: RouteRow) -> Result<ProxyRoute, ApiError> {
    let port = u16::try_from(row.target_port)
        .map_err(|_| bad("invalid", "target port is out of range"))?;
    let container = match (row.compose_service, row.stack_container, row.project) {
        (Some(_), Some(container), _) => container,
        (Some(service), None, Some(project)) => format!("{project}-{service}-1"),
        _ => row.container_name.unwrap_or(row.service_name),
    };
    Ok(ProxyRoute {
        name: router_name(row.id),
        host: row.host,
        path_prefix: row.path_prefix,
        container,
        port,
        https_redirect: row.https_redirect,
        tls: tls_mode(&row.ssl_mode)?,
        basic_auth_user: row.basic_auth_user,
        basic_auth_hash: row.basic_auth_hash,
        gate: false,
        access_handoff: false,
        access_required: None,
        access_bypass_paths: Vec::new(),
    })
}

pub(crate) fn router_name(id: Uuid) -> String {
    let compact = id.to_string().replace('-', "");
    format!("r{}", &compact[..12])
}

pub(crate) fn tls_mode(value: &str) -> Result<TlsMode, ApiError> {
    match value {
        "letsencrypt" => Ok(TlsMode::LetsEncrypt),
        "custom" => Ok(TlsMode::Custom),
        "none" => Ok(TlsMode::None),
        _ => Err(bad(
            "invalid",
            "ssl mode must be letsencrypt, custom, or none",
        )),
    }
}

async fn write_certificates(
    state: &AppState,
    driver: &dyn NodeDriver,
) -> Result<Vec<TlsMaterial>, ApiError> {
    let rows = sqlx::query_as!(
        CertBlob,
        r#"
        SELECT id, cert_pem_enc, key_pem_enc, chain_pem_enc
        FROM certificates
        ORDER BY created_at
        "#
    )
    .fetch_all(&state.pool)
    .await
    .map_err(ApiError::database)?;
    let mut materials = Vec::new();
    for row in rows {
        let cert = decrypt_pem(&state.cipher, &row.cert_pem_enc)?;
        let key = decrypt_pem(&state.cipher, &row.key_pem_enc)?;
        let mut full = cert;
        if let Some(chain) = row.chain_pem_enc {
            let chain = decrypt_pem(&state.cipher, &chain)?;
            if !full.ends_with('\n') {
                full.push('\n');
            }
            full.push_str(&chain);
        }
        let cert_rel = format!("traefik/certs/{}.crt", row.id);
        let key_rel = format!("traefik/certs/{}.key", row.id);
        driver
            .write_file(&cert_rel, full.as_bytes())
            .await
            .map_err(core_error)?;
        driver
            .write_file(&key_rel, key.as_bytes())
            .await
            .map_err(core_error)?;
        materials.push(TlsMaterial {
            cert_file: format!("{TRAEFIK_CERT_DIR}/{}.crt", row.id),
            key_file: format!("{TRAEFIK_CERT_DIR}/{}.key", row.id),
        });
    }
    Ok(materials)
}

fn decrypt_pem(cipher: &dymini_panel_core::Cipher, blob: &[u8]) -> Result<String, ApiError> {
    let bytes = cipher.decrypt(blob).map_err(|_| {
        ApiError::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "crypto_error",
            "stored certificate could not be decrypted",
        )
    })?;
    String::from_utf8(bytes).map_err(|_| bad("invalid", "stored certificate is not UTF-8"))
}

pub fn expiry_unix_to_time(unix: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(unix, 0).unwrap_or(DateTime::UNIX_EPOCH)
}
