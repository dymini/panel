use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::header;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::*;
use crate::Config;

fn state(pool: sqlx::PgPool) -> AppState {
    let vars = HashMap::from([
        ("DATABASE_URL".into(), "postgres://localhost/panel".into()),
        ("DYMINI_PANEL_MASTER_KEY".into(), "cc".repeat(32)),
        (
            "DYMINI_PANEL_DATA_DIR".into(),
            std::env::temp_dir()
                .join(format!("dymini-panel-tunnel-{}", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "DYMINI_PANEL_DOCKER_SOCKET".into(),
            "/no-test-docker.sock".into(),
        ),
    ]);
    AppState::new(pool, Config::from_map(&vars, |_| unreachable!()).unwrap())
}

async fn serve(app: axum::Router) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (addr, task)
}

fn route(host: &str, prefix: &str, upstream: SocketAddr) -> ProxyRoute {
    ProxyRoute {
        name: "test".into(),
        host: host.into(),
        path_prefix: prefix.into(),
        container: upstream.ip().to_string(),
        port: upstream.port(),
        https_redirect: false,
        tls: dymini_panel_core::TlsMode::None,
        basic_auth_user: None,
        basic_auth_hash: None,
        gate: false,
        access_handoff: false,
        access_required: None,
        access_bypass_paths: Vec::new(),
    }
}

#[tokio::test]
async fn streams_http_and_websocket_over_the_origin() {
    let state = state(
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/panel")
            .unwrap(),
    );
    let plain = axum::Router::new().fallback(|| async { "fallback" });
    let (chunks, stream) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(2);
    let stream = std::sync::Mutex::new(Some(stream));
    let upstream = axum::Router::new()
        .route(
            "/api/live",
            axum::routing::get({
                let stream = Arc::new(stream);
                move || async move {
                    let stream = stream.lock().unwrap().take().unwrap();
                    Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(stream))
                }
            }),
        )
        .route(
            "/api/ws",
            axum::routing::get(|ws: WebSocketUpgrade| async {
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(Message::Text(message))) = socket.next().await {
                        socket.send(Message::Text(message)).await.unwrap();
                    }
                })
            }),
        )
        .fallback(|request: axum::extract::Request| async {
            let headers = request.headers();
            assert_eq!(headers[header::HOST], "app.example.com");
            assert_eq!(headers["x-forwarded-host"], "app.example.com");
            assert_eq!(headers["x-forwarded-proto"], "https");
            assert_eq!(headers["x-forwarded-for"], "203.0.113.17");
            assert_eq!(request.uri(), "/api%2Fupload?q=%2F&name=file");
            for header in [
                "x-hop",
                "x-dymini-panel-access-email",
                "x-rudder-access-user",
            ] {
                assert!(!headers.contains_key(header));
            }
            let mut response = Response::new(request.into_body());
            response.headers_mut().insert(
                header::CONNECTION,
                HeaderValue::from_static("x-upstream-hop"),
            );
            response
                .headers_mut()
                .insert("x-upstream-hop", HeaderValue::from_static("only-upstream"));
            response
        });
    let (upstream, upstream_task) = serve(upstream).await;
    let (plain, plain_task) = serve(plain).await;
    let routes = [
        route("app.example.com", "/", plain),
        route("app.example.com", "/api/", upstream),
        route("direct.example.com", "/", plain),
    ];
    state
        .tunnel_proxy
        .publish(Uuid::new_v4(), &routes, None, &["app.example.com".into()])
        .unwrap();
    let (addr, proxy_task) = serve(router(state.clone())).await;
    let url = format!("http://{addr}");
    let client = reqwest::Client::new();
    let payload = vec![b'!'; 256 * 1024];
    let response = client
        .post(format!("{url}/api%2f%75pload?q=%2F&name=file"))
        .header(header::HOST, "APP.example.com")
        .header(header::CONNECTION, "x-hop")
        .header("x-hop", "only-downstream")
        .header("cf-connecting-ip", "203.0.113.17")
        .header("x-forwarded-for", "198.51.100.3")
        .header("x-dymini-panel-access-email", "not-verified@example.com")
        .header("x-rudder-access-user", "not-verified")
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-upstream-hop"));
    assert_eq!(response.bytes().await.unwrap(), payload);
    chunks
        .send(Ok(bytes::Bytes::from_static(b"first")))
        .await
        .unwrap();
    let mut stream = tokio::time::timeout(
        Duration::from_secs(3),
        client
            .get(format!("{url}/api/live"))
            .header(header::HOST, "app.example.com")
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), stream.chunk())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        "first",
    );
    chunks
        .send(Ok(bytes::Bytes::from_static(b"second")))
        .await
        .unwrap();
    drop(chunks);
    assert_eq!(stream.chunk().await.unwrap().unwrap(), "second");
    assert!(stream.chunk().await.unwrap().is_none());

    let get = |name: &str| client.get(&url).header(header::HOST, name);
    assert_eq!(
        get("app.example.com")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "fallback"
    );
    assert_eq!(
        get("direct.example.com").send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );

    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMessage};
    let mut request = format!("ws://{addr}/api/ws").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::HOST, HeaderValue::from_static("app.example.com"));
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    socket
        .send(WsMessage::Text("agent traffic".into()))
        .await
        .unwrap();
    assert_eq!(
        socket.next().await.unwrap().unwrap(),
        WsMessage::Text("agent traffic".into())
    );
    state.tunnel_proxy.retain_hosts(&[]);
    assert_eq!(
        get("app.example.com").send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    socket.close(None).await.unwrap();
    for task in [proxy_task, plain_task, upstream_task] {
        task.abort();
    }
}

#[tokio::test]
async fn checks_basic_auth_before_forwarding() {
    let state = state(
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/panel")
            .unwrap(),
    );
    let (upstream, upstream_task) = serve(axum::Router::new().fallback(|| async { "ok" })).await;
    let mut protected = route("app.example.com", "/", upstream);
    protected.basic_auth_user = Some("owner".into());
    protected.basic_auth_hash = Some(bcrypt::hash("password", 4).unwrap());
    state
        .tunnel_proxy
        .publish(
            Uuid::new_v4(),
            &[protected],
            None,
            &["app.example.com".into()],
        )
        .unwrap();
    let (addr, proxy_task) = serve(router(state)).await;
    let client = reqwest::Client::new();
    let get = || {
        client
            .get(format!("http://{addr}"))
            .header(header::HOST, "app.example.com")
    };
    let response = get().send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(
        get()
            .basic_auth("owner", Some("wrong"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get()
            .basic_auth("owner", Some("password"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "ok"
    );
    proxy_task.abort();
    upstream_task.abort();
}

#[sqlx::test(migrations = "./migrations")]
async fn applies_access_and_rate_limits_inside_the_proxy(pool: sqlx::PgPool) {
    let state = state(pool.clone());
    crate::db::ensure_local_server(&pool).await.unwrap();
    let server: Uuid = sqlx::query_scalar("SELECT id FROM servers WHERE kind='local'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let project: Uuid =
        sqlx::query_scalar("INSERT INTO projects (name) VALUES ('tunnel-proxy') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let environment: Uuid = sqlx::query_scalar(
        "INSERT INTO environments(project_id,name) VALUES($1,'test') RETURNING id",
    )
    .bind(project)
    .fetch_one(&pool)
    .await
    .unwrap();
    let service: Uuid = sqlx::query_scalar(
        "INSERT INTO services(environment_id,server_id,name,kind) VALUES($1,$2,'tunnel-proxy','application') RETURNING id",
    ).bind(environment).bind(server).fetch_one(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO domains(service_id,host,target_port,ssl_mode) VALUES($1,'app.example.com',8080,'none')",
    )
    .bind(service)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE access_settings SET portal_host='access.example.com' WHERE id")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO access_policies(service_id,enabled,bypass_paths) VALUES($1,TRUE,ARRAY['/machine'])")
        .bind(service).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO rate_limit_rules(name,host,path_prefix,limit_count,window_secs,key_kind) VALUES('test','app.example.com','/machine',1,60,'ip')")
        .execute(&pool).await.unwrap();

    let (upstream, upstream_task) =
        serve(axum::Router::new().fallback(|| async { "upstream" })).await;
    let (panel, panel_task) = serve(axum::Router::new().fallback(|| async { "handoff" })).await;
    let mut protected = route("app.example.com", "/", upstream);
    protected.gate = true;
    protected.access_handoff = true;
    let gate = EdgeGate {
        secret: "unused-by-rust-proxy".into(),
        panel_container: panel.ip().to_string(),
        panel_port: panel.port(),
    };
    state
        .tunnel_proxy
        .publish(
            server,
            &[protected],
            Some(&gate),
            &["app.example.com".into()],
        )
        .unwrap();
    let (addr, proxy_task) = serve(router(state.clone())).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let get = |path| {
        client
            .get(format!("http://{addr}{path}"))
            .header(header::HOST, "app.example.com")
            .header("cf-connecting-ip", "203.0.113.17")
    };
    assert_eq!(
        get("/private").send().await.unwrap().status(),
        StatusCode::TEMPORARY_REDIRECT
    );
    assert_eq!(
        get("/_dymini_panel/callback")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "handoff"
    );
    assert_eq!(
        get("/machine/job")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "upstream"
    );
    let limited = get("/machine%2Fjob").send().await.unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers().contains_key(header::RETRY_AFTER));
    for task in [proxy_task, panel_task, upstream_task] {
        task.abort();
    }

    sqlx::query("INSERT INTO domains(service_id,host,path_prefix,target_port,ssl_mode,cache_enabled) VALUES($1,'app.example.com','/cached',8080,'none',TRUE)")
        .bind(service).execute(&pool).await.unwrap();
    crate::publish::stage_tunnel_routes(&state, &["app.example.com".into()])
        .await
        .unwrap();
    let (cached, _) = state
        .tunnel_proxy
        .lookup("app.example.com", "/cached/file")
        .unwrap();
    assert_eq!(cached.upstream.host(), dymini_panel_core::CACHE_CONTAINER);
    assert_eq!(
        cached.upstream.port_u16(),
        Some(dymini_panel_core::CACHE_PORT)
    );
    assert!(cached.gate);
    let rules = std::fs::read(
        state
            .config
            .data_dir
            .join(dymini_panel_core::CACHE_RULES_FILE),
    )
    .unwrap();
    let rules: serde_json::Value = serde_json::from_slice(&rules).unwrap();
    assert_eq!(rules["sites"][0]["upstream"], "tunnel-proxy:8080");
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[test]
fn shares_one_canonical_path_with_routing_gate_and_upstream() {
    assert_eq!(normalize_path("/").unwrap(), "/");
    assert_eq!(
        normalize_path("/machine/%2e%2e/private/").unwrap(),
        "/private/"
    );
    assert_eq!(
        normalize_path("/api//a%20b/%c3%a9").unwrap(),
        "/api/a%20b/%C3%A9"
    );
    assert_eq!(normalize_path("/./../a/b/..").unwrap(), "/a/");
    assert!(normalize_path("/%").is_err());
    assert_eq!(normalize_path("/api%2Ffile").unwrap(), "/api%2Ffile");
    assert_eq!(routing_path("/api%2Ffile").unwrap(), "/api/file");
    assert!(routing_path("/api%2F..%2Fprivate").is_none());
    assert!(normalize_path("/api%5Cfile").is_err());
}

#[sqlx::test(migrations = "./migrations")]
async fn published_static_hosts_work_through_tunnel_origin(pool: sqlx::PgPool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let panel_addr = listener.local_addr().unwrap();
    let vars = HashMap::from([
        ("DATABASE_URL".into(), "postgres://localhost/panel".into()),
        ("DYMINI_PANEL_MASTER_KEY".into(), "cc".repeat(32)),
        (
            "DYMINI_PANEL_DATA_DIR".into(),
            std::env::temp_dir()
                .join(format!("dymini-static-tunnel-{}", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "DYMINI_PANEL_DOCKER_SOCKET".into(),
            "/no-test-docker.sock".into(),
        ),
    ]);
    let mut config = Config::from_map(&vars, |_| unreachable!()).unwrap();
    config.static_origin_port = panel_addr.port();
    config.self_container = "127.0.0.1".into();
    let state = AppState::new(pool.clone(), config);
    crate::db::ensure_local_server(&pool).await.unwrap();
    let shared: Uuid = sqlx::query_scalar("INSERT INTO static_page_hosts(host,mode,routing_mode,ssl_mode) VALUES('pages.example.com','shared','cloudflare','none') RETURNING id").fetch_one(&pool).await.unwrap();
    let dedicated: Uuid = sqlx::query_scalar("INSERT INTO static_page_hosts(host,mode,routing_mode,ssl_mode) VALUES('site.example.com','dedicated','cloudflare','none') RETURNING id").fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO static_pages(host_id,mode,slug,name,html) VALUES ($1,'shared','first','First','First page'),($1,'shared','second','Second','Second page'),($2,'dedicated','','Site','Dedicated page')").bind(shared).bind(dedicated).execute(&pool).await.unwrap();
    crate::publish::stage_tunnel_routes(
        &state,
        &["pages.example.com".into(), "site.example.com".into()],
    )
    .await
    .unwrap();
    let panel_app = crate::static_page_router(state.clone());
    let panel = tokio::spawn(async move { axum::serve(listener, panel_app).await.unwrap() });
    let (addr, proxy) = serve(router(state.clone())).await;
    let client = reqwest::Client::new();
    for (host, path, expected) in [
        ("pages.example.com", "/first", "First page"),
        ("pages.example.com", "/second", "Second page"),
        ("site.example.com", "/", "Dedicated page"),
    ] {
        let response = client
            .get(format!("http://{addr}{path}"))
            .header(header::HOST, host)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), expected);
    }
    let response = client
        .get(format!("http://{addr}/api/v1/system"))
        .header(header::HOST, "site.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    sqlx::query("DELETE FROM static_page_hosts WHERE id=$1")
        .bind(dedicated)
        .execute(&pool)
        .await
        .unwrap();
    let stale_route = client
        .get(format!("http://{addr}/api/v1/system"))
        .header(header::HOST, "site.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(stale_route.status(), StatusCode::NOT_FOUND);
    proxy.abort();
    panel.abort();
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn forwards_peer_primary_routes_and_blocks_forwarding_loops() {
    let state = state(
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/panel")
            .unwrap(),
    );
    let peer_app = axum::Router::new().fallback(|req: axum::extract::Request| async move {
        let hop = req
            .headers()
            .get("x-dymini-peer-hop")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        format!("peer-ok:{hop}")
    });
    let (peer_addr, peer_task) = serve(peer_app).await;
    state
        .tunnel_proxy
        .publish_with_peers(
            Uuid::new_v4(),
            &[],
            None,
            &["single.example.com".into()],
            &[PeerForwardRoute {
                host: "single.example.com".into(),
                path_prefix: "/".into(),
                authority: peer_addr.to_string(),
            }],
        )
        .unwrap();
    let (proxy_addr, proxy_task) = serve(router(state)).await;
    let client = reqwest::Client::new();

    // First hop succeeds and tags X-Dymini-Peer-Hop: 1.
    let ok = client
        .get(format!("http://{proxy_addr}/hello"))
        .header(header::HOST, "single.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(ok.text().await.unwrap(), "peer-ok:1");

    // Request already carrying X-Dymini-Peer-Hop: 1 is rejected with 508 Loop Detected.
    let loop_resp = client
        .get(format!("http://{proxy_addr}/hello"))
        .header(header::HOST, "single.example.com")
        .header("x-dymini-peer-hop", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(loop_resp.status(), StatusCode::LOOP_DETECTED);

    proxy_task.abort();
    peer_task.abort();
}
