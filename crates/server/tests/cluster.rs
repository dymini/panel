//! Dual-primary cluster integration tests: primary node creation, one-command
//! join bootstrap (bridge and direct DB modes), shared Cloudflare Tunnel token
//! handoff, single-use join token replay rejection, db-tunnel authentication and
//! loop protection, active-active service replication, and node removal.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

fn test_state(pool: PgPool, overrides: &[(&str, &str)]) -> dymini_panel_server::AppState {
    let mut vars = HashMap::from([
        (
            "DATABASE_URL".into(),
            "postgres://dymini:secret@dymini-panel-postgres:5432/dymini".into(),
        ),
        ("DYMINI_PANEL_MASTER_KEY".into(), "ab".repeat(32)),
        (
            "DYMINI_PANEL_DATA_DIR".into(),
            std::env::temp_dir()
                .join(format!("dymini-cluster-test-{}", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "DYMINI_PANEL_DOCKER_SOCKET".into(),
            "/no-test-docker.sock".into(),
        ),
        (
            "DYMINI_PANEL_PUBLIC_URL".into(),
            "https://panel.example.com".into(),
        ),
        ("DYMINI_PANEL_COOKIE_SECURE".into(), "false".into()),
        ("DYMINI_PANEL_SETUP_TOKEN".into(), "setup-test-token".into()),
    ]);
    for (k, v) in overrides {
        vars.insert((*k).into(), (*v).into());
    }
    let config = dymini_panel_server::Config::from_map(&vars, |_| unreachable!()).unwrap();
    dymini_panel_server::AppState::new(pool, config)
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn setup_admin(app: &axum::Router) -> (String, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/setup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "email": "admin@example.com",
                        "password": "very-strong-password-123",
                        "display_name": "Admin",
                        "setup_token": "setup-test-token"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            s.split(';').next().map(str::to_owned)
        })
        .unwrap();
    let body = json_body(resp).await;
    let csrf = body["csrf_token"].as_str().unwrap().to_owned();
    (cookie, csrf)
}

async fn authed_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    cookie: &str,
    csrf: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .header("x-csrf-token", csrf);
    let req = if let Some(json_val) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        builder.body(Body::from(json_val.to_string())).unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let val = json_body(resp).await;
    (status, val)
}

#[sqlx::test(migrations = "./migrations")]
async fn dual_primary_join_shared_tunnel_and_service_replication(pool: PgPool) {
    // Seed the local primary server row and an active Cloudflare Tunnel with a real encrypted token.
    let local_id: Uuid = sqlx::query_scalar(
        "INSERT INTO servers (name, kind, status, description, tunnel_enabled, tunnel_replicas) \
         VALUES ('local', 'local', 'online', 'Primary 1', TRUE, 2) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // A tunnel was added after an IP-based install. Commands and bootstrap
    // must agree on the reachable HTTPS address.
    sqlx::query("UPDATE panel_settings SET panel_domain = 'panel.example.com' WHERE id = TRUE")
        .execute(&pool)
        .await
        .unwrap();
    let state = test_state(
        pool.clone(),
        &[("DYMINI_PANEL_PUBLIC_URL", "http://192.0.2.1:3000")],
    );
    state.set_self_server_id(local_id);

    let tunnel_secret = "eyJhIjoiYWNjb3VudCIsInQiOiJ0dW5uZWwtMTIzIiwicyI6InNlY3JldCJ9";
    let enc_tunnel_token = state.cipher.encrypt(tunnel_secret.as_bytes()).unwrap();
    sqlx::query(
        "UPDATE cloudflare_settings \
         SET account_id = '0123456789abcdef0123456789abcdef', \
             tunnel_id = '4f1c5f1e-2f64-4a5b-9d0f-3a8e7d9c1b22', \
             tunnel_name = 'dymini-panel-ha', \
             tunnel_token_enc = $1, \
             replicas = 2, \
             tunnel_published = TRUE, \
             cloudflared_version = '2026.11.0' \
         WHERE id = TRUE",
    )
    .bind(enc_tunnel_token)
    .execute(&pool)
    .await
    .unwrap();

    let app = dymini_panel_server::router(state.clone());
    let (cookie, csrf) = setup_admin(&app).await;

    // 1. Installer script is served at both /install-primary.sh and /mcp/install-primary.sh.
    for path in ["/install-primary.sh", "/mcp/install-primary.sh"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "path {path}");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let script = String::from_utf8(body.to_vec()).unwrap();
        assert!(script.contains("install-primary.sh") || script.contains("db-bridge"));
    }

    // 2. Create Primary Node 2 and get a single-command deploy line.
    let (status, created) = authed_json(
        &app,
        "POST",
        "/api/v1/cluster/primaries",
        &cookie,
        &csrf,
        Some(json!({
            "name": "primary-2",
            "public_ip": "203.0.113.20",
            "peer_url": "http://10.0.0.2:8081",
            "database_mode": "bridge",
            "tunnel_enabled": true,
            "tunnel_replicas": 2,
            "close_ports": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "created: {created}");
    let node2_id = created["node"]["id"].as_str().unwrap().to_owned();
    let join_token = created["join_token"].as_str().unwrap().to_owned();
    let join_cmd = created["join_command"].as_str().unwrap();
    assert!(join_token.starts_with("pjoin_"));
    assert!(join_cmd.contains("https://panel.example.com/mcp/install-primary.sh"));
    assert!(join_cmd.contains(&join_token));

    // 3. Exchange one-time join token over /mcp/api/v1/cluster/join (survives Cloudflare Access bypass).
    let join_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp/api/v1/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "join_token": join_token, "hostname": "vps-sg-02" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(join_resp.status(), StatusCode::OK);
    let join_data = json_body(join_resp).await;
    assert_eq!(join_data["node_id"].as_str().unwrap(), node2_id);
    assert_eq!(
        join_data["master_key_hex"].as_str().unwrap(),
        "ab".repeat(32)
    );
    assert_eq!(join_data["database_mode"].as_str().unwrap(), "bridge");
    assert_eq!(
        join_data["database_url"].as_str().unwrap(),
        "postgres://dymini:secret@dymini-panel-db-bridge:5432/dymini"
    );
    assert!(join_data["bridge_token"]
        .as_str()
        .unwrap()
        .starts_with("pnode_"));
    assert_eq!(
        join_data["bridge_upstream"].as_str().unwrap(),
        "https://panel.example.com/mcp/api/v1/cluster/db-tunnel"
    );
    assert_eq!(join_data["public_url"], "https://panel.example.com");
    assert_eq!(join_data["bridge_url_explicit"], false);
    assert_eq!(join_data["close_ports"].as_bool(), Some(true));
    assert_eq!(
        join_data["tunnel"]["tunnel_id"].as_str().unwrap(),
        "4f1c5f1e-2f64-4a5b-9d0f-3a8e7d9c1b22"
    );
    assert_eq!(
        join_data["tunnel"]["tunnel_token"].as_str().unwrap(),
        tunnel_secret
    );
    assert_eq!(
        join_data["tunnel"]["cloudflared_image"].as_str().unwrap(),
        "cloudflare/cloudflared:2026.11.0"
    );
    assert_eq!(join_data["tunnel"]["replicas"].as_i64(), Some(2));

    // 4. Replaying the same one-time join token is rejected.
    let replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "join_token": join_token, "hostname": "attacker" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);

    // 5. Rotate join token with direct shared PostgreSQL URL and verify encrypted handoff.
    let (status, rotated) = authed_json(
        &app,
        "POST",
        &format!("/api/v1/cluster/primaries/{node2_id}/join-token"),
        &cookie,
        &csrf,
        Some(json!({
            "database_mode": "direct",
            "database_url": "postgres://shared:pass@10.0.0.50:5432/dymini",
            "tunnel_replicas": 3
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rotated: {rotated}");
    let rotated_token = rotated["join_token"].as_str().unwrap();
    let direct_join = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "join_token": rotated_token, "hostname": "vps-sg-02" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(direct_join.status(), StatusCode::OK);
    let direct_data = json_body(direct_join).await;
    assert_eq!(direct_data["database_mode"].as_str().unwrap(), "direct");
    assert_eq!(
        direct_data["database_url"].as_str().unwrap(),
        "postgres://shared:pass@10.0.0.50:5432/dymini"
    );
    assert!(direct_data["bridge_token"].is_null());
    assert_eq!(direct_data["tunnel"]["replicas"].as_i64(), Some(3));

    // 6. Cluster overview lists both primary nodes.
    let (status, overview) = authed_json(
        &app,
        "GET",
        "/api/v1/cluster/primaries",
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview["primaries"].as_array().unwrap().len(), 2);
    assert_eq!(
        overview["self_node_id"].as_str().unwrap(),
        local_id.to_string()
    );

    // 7. Update primary-2 settings and verify route version advances.
    let before_ver: i64 =
        sqlx::query_scalar("SELECT cluster_route_version FROM panel_settings WHERE id = TRUE")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (status, updated) = authed_json(
        &app,
        "PATCH",
        &format!("/api/v1/cluster/primaries/{node2_id}"),
        &cookie,
        &csrf,
        Some(json!({ "tunnel_replicas": 1, "tunnel_enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["tunnel_replicas"].as_i64(), Some(1));
    let after_ver: i64 =
        sqlx::query_scalar("SELECT cluster_route_version FROM panel_settings WHERE id = TRUE")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(after_ver > before_ver);

    // 8. Active-active service replication across both primary nodes.
    let (status, proj) = authed_json(
        &app,
        "POST",
        "/api/v1/projects",
        &cookie,
        &csrf,
        Some(json!({ "name": "shop" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, env) = authed_json(
        &app,
        "POST",
        &format!(
            "/api/v1/projects/{}/environments",
            proj["id"].as_str().unwrap()
        ),
        &cookie,
        &csrf,
        Some(json!({ "name": "prod" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, svc) = authed_json(
        &app,
        "POST",
        &format!(
            "/api/v1/environments/{}/services",
            env["id"].as_str().unwrap()
        ),
        &cookie,
        &csrf,
        Some(json!({
            "name": "web",
            "kind": "application",
            "server_id": local_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let svc_id = svc["id"].as_str().unwrap();

    let (status, rep) = authed_json(
        &app,
        "PATCH",
        &format!("/api/v1/services/{svc_id}/replication"),
        &cookie,
        &csrf,
        Some(json!({ "cluster_replicated": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rep: {rep}");
    assert_eq!(rep["cluster_replicated"].as_bool(), Some(true));
    assert_eq!(rep["eligible"].as_bool(), Some(true));
    assert_eq!(rep["nodes"].as_array().unwrap().len(), 2);

    // 9. Deleting the local primary is refused; deleting peer primary-2 succeeds.
    let (status, _) = authed_json(
        &app,
        "DELETE",
        &format!("/api/v1/cluster/primaries/{local_id}"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = authed_json(
        &app,
        "DELETE",
        &format!("/api/v1/cluster/primaries/{node2_id}"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[sqlx::test(migrations = "./migrations")]
async fn db_tunnel_rejects_unauthenticated_and_prevents_bridge_loops(pool: PgPool) {
    // When running in db_bridge_mode, /api/v1/cluster/db-tunnel MUST return 503 with loop header
    // so Cloudflare Tunnel round-robin never loops back to a bridged node.
    let bridged_state = test_state(pool.clone(), &[("DYMINI_PANEL_DB_BRIDGE", "true")]);
    let bridged_app = dymini_panel_server::router(bridged_state);
    let resp = bridged_app
        .oneshot(
            Request::builder()
                .uri("/mcp/api/v1/cluster/db-tunnel")
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers()
            .get("x-dymini-not-db-host")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    // On a direct DB host, missing or invalid bearer token returns 401.
    let direct_state = test_state(pool, &[("DYMINI_PANEL_DB_BRIDGE", "false")]);
    let direct_app = dymini_panel_server::router(direct_state);
    let resp = direct_app
        .oneshot(
            Request::builder()
                .uri("/mcp/api/v1/cluster/db-tunnel")
                .header(header::AUTHORIZATION, "Bearer pnode_invalid")
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "./migrations")]
async fn db_bridge_tunnels_tcp_bytes_over_authenticated_websocket(pool: PgPool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Spin up a fake PostgreSQL echo server on an ephemeral loopback port.
    let fake_pg = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake_pg_addr = fake_pg.local_addr().unwrap();
    let pg_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = fake_pg.accept().await {
            let mut buf = [0u8; 64];
            if let Ok(n) = stream.read(&mut buf).await {
                let _ = stream.write_all(&buf[..n]).await;
            }
        }
    });

    // Seed a primary node with a known cluster bearer token hash.
    let token = "pnode_live_bridge_secret_token";
    let token_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(token.as_bytes()))
    };
    sqlx::query(
        "INSERT INTO servers (name, kind, status, cluster_token_hash) \
         VALUES ('primary-2', 'primary', 'online', $1)",
    )
    .bind(&token_hash)
    .execute(&pool)
    .await
    .unwrap();

    // Serve the real panel router pointing DATABASE_URL at our fake TCP port.
    let db_url = format!("postgres://u:p@127.0.0.1:{}/db", fake_pg_addr.port());
    let state = test_state(
        pool,
        &[
            ("DATABASE_URL", &db_url),
            ("DYMINI_PANEL_DB_BRIDGE", "false"),
        ],
    );
    let app = dymini_panel_server::router(state);
    let panel_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let panel_addr = panel_listener.local_addr().unwrap();
    let panel_task = tokio::spawn(async move {
        axum::serve(
            panel_listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    // Start the real `run_db_bridge` TCP-to-WSS tunnel on an ephemeral local port.
    let bridge_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge_addr = bridge_probe.local_addr().unwrap();
    drop(bridge_probe);
    let upstream = format!("http://{panel_addr}");
    let bridge_task = tokio::spawn(async move {
        let _ = dymini_panel_server::run_db_bridge(&upstream, token, bridge_addr).await;
    });

    // Wait briefly for bridge listener, then send bytes over TCP and verify round-trip echo.
    let mut client = None;
    for _ in 0..30 {
        if let Ok(stream) = tokio::net::TcpStream::connect(bridge_addr).await {
            client = Some(stream);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let mut client = client.expect("db-bridge should accept TCP connections");
    client.write_all(b"PG-WIRE-HELLO").await.unwrap();
    let mut reply = [0u8; 13];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"PG-WIRE-HELLO");

    bridge_task.abort();
    panel_task.abort();
    pg_task.abort();
}

#[sqlx::test(migrations = "./migrations")]
async fn auto_converts_databases_to_parallel_ha_when_new_primary_node_joins(pool: PgPool) {
    let local_id: Uuid = sqlx::query_scalar(
        "INSERT INTO servers (name, kind, status, description, tunnel_enabled, tunnel_replicas) \
         VALUES ('local', 'local', 'online', 'Primary 1', TRUE, 2) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let state = test_state(pool.clone(), &[]);
    state.set_self_server_id(local_id);
    let app = dymini_panel_server::router(state.clone());
    let (cookie, csrf) = setup_admin(&app).await;

    // Seed a project + environment + three running databases: Postgres, Redis, and MongoDB.
    let project_id: Uuid =
        sqlx::query_scalar("INSERT INTO projects (name) VALUES ('ha-demo') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let env_id: Uuid = sqlx::query_scalar(
        "INSERT INTO environments (project_id, name) VALUES ($1, 'production') RETURNING id",
    )
    .bind(project_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    let pg_id: Uuid = sqlx::query_scalar(
        "INSERT INTO services (environment_id, server_id, name, kind, status, spec, source_type) \
         VALUES ($1, $2, 'main-pg', 'database', 'running', $3, 'database') RETURNING id",
    )
    .bind(env_id)
    .bind(local_id)
    .bind(json!({
        "engine": "postgres",
        "version": "16",
        "database": "app",
        "username": "app",
        "container": "main-pg-abc123",
        "volume": "db-main-pg-abc123",
        "port": 5432
    }))
    .fetch_one(&pool)
    .await
    .unwrap();

    let redis_id: Uuid = sqlx::query_scalar(
        "INSERT INTO services (environment_id, server_id, name, kind, status, spec, source_type) \
         VALUES ($1, $2, 'main-redis', 'database', 'running', $3, 'database') RETURNING id",
    )
    .bind(env_id)
    .bind(local_id)
    .bind(json!({
        "engine": "redis",
        "version": "7.4",
        "database": "app",
        "username": "",
        "container": "main-redis-def456",
        "volume": "db-main-redis-def456",
        "port": 6379
    }))
    .fetch_one(&pool)
    .await
    .unwrap();

    let mongo_id: Uuid = sqlx::query_scalar(
        "INSERT INTO services (environment_id, server_id, name, kind, status, spec, source_type) \
         VALUES ($1, $2, 'main-mongo', 'database', 'running', $3, 'database') RETURNING id",
    )
    .bind(env_id)
    .bind(local_id)
    .bind(json!({
        "engine": "mongo",
        "version": "8",
        "database": "app",
        "username": "app",
        "container": "main-mongo-789012",
        "volume": "db-main-mongo-789012",
        "port": 27017
    }))
    .fetch_one(&pool)
    .await
    .unwrap();

    // With only 1 primary node online, auto-conversion does nothing.
    let converted_single = dymini_panel_server::database_ha::auto_enable_for_cluster(&state)
        .await
        .unwrap();
    assert_eq!(converted_single, 0);

    // Add a second primary node, join it, and mark it online (simulating successful join + heartbeat).
    let (status, created) = authed_json(
        &app,
        "POST",
        "/api/v1/cluster/primaries",
        &cookie,
        &csrf,
        Some(json!({ "name": "primary-2", "database_mode": "bridge" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let peer_id = Uuid::parse_str(created["node"]["id"].as_str().unwrap()).unwrap();
    let join_token = created["join_token"].as_str().unwrap().to_owned();

    let join_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/cluster/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "join_token": join_token, "hostname": "primary-2.internal" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(join_resp.status(), StatusCode::OK);
    let join_body = json_body(join_resp).await;
    let peer_bridge_token = join_body["bridge_token"].as_str().unwrap().to_owned();

    sqlx::query("UPDATE servers SET status = 'online', last_heartbeat_at = now() WHERE id = $1")
        .bind(peer_id)
        .execute(&pool)
        .await
        .unwrap();

    // Now that the 2nd primary node is online, auto-conversion automatically enables HA for Postgres and Redis,
    // while leaving MongoDB standalone.
    let converted = dymini_panel_server::database_ha::auto_enable_for_cluster(&state)
        .await
        .unwrap();
    assert_eq!(converted, 2);

    // Inspect Postgres HA status via API.
    let (status, pg_ha) = authed_json(
        &app,
        "GET",
        &format!("/api/v1/services/{pg_id}/database-ha"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pg_ha["ha_enabled"], true);
    assert_eq!(pg_ha["ha_mode"], "auto");
    assert_eq!(pg_ha["eligible"], true);
    assert_eq!(pg_ha["read_replica_host"], "main-pg-abc123-replica");
    assert_eq!(pg_ha["nodes"].as_array().unwrap().len(), 2);

    // Inspect MongoDB HA status: ineligible with clear reason.
    let (status, mongo_ha) = authed_json(
        &app,
        "GET",
        &format!("/api/v1/services/{mongo_id}/database-ha"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mongo_ha["ha_enabled"], false);
    assert_eq!(mongo_ha["eligible"], false);
    assert!(mongo_ha["reason"].as_str().unwrap().contains("PostgreSQL"));

    // Cluster overview includes auto_database_ha and ha_databases.
    let (status, overview) = authed_json(
        &app,
        "GET",
        "/api/v1/cluster/primaries",
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview["auto_database_ha"], true);
    assert_eq!(overview["auto_database_ha_failover"], false);
    assert_eq!(overview["ha_databases"].as_array().unwrap().len(), 2);

    // Service DB tunnel authenticates peer token and reaches active primary (426 without WS upgrade).
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/cluster/service-db-tunnel/{pg_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let no_ws = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/cluster/service-db-tunnel/{pg_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {peer_bridge_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_ws.status(), StatusCode::UPGRADE_REQUIRED);

    // Disabling HA on Postgres sets ha_opt_out = true so auto-enabler does NOT override the operator.
    let (status, disabled) = authed_json(
        &app,
        "PATCH",
        &format!("/api/v1/services/{pg_id}/database-ha"),
        &cookie,
        &csrf,
        Some(json!({ "ha_enabled": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(disabled["ha_enabled"], false);
    assert_eq!(disabled["ha_opt_out"], true);
    assert_eq!(disabled["ha_mode"], "standalone");

    let converted_again = dymini_panel_server::database_ha::auto_enable_for_cluster(&state)
        .await
        .unwrap();
    assert_eq!(converted_again, 0);

    // Promoting a standby that is still `pending` (not yet streaming) MUST be rejected to prevent data loss.
    let (status, not_ready) = authed_json(
        &app,
        "POST",
        &format!("/api/v1/services/{redis_id}/database-ha/promote"),
        &cookie,
        &csrf,
        Some(json!({ "target_server_id": peer_id })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(not_ready["error"]["code"], "standby_not_ready");

    // Once the standby reports `streaming`, promotion succeeds cleanly.
    sqlx::query(
        "UPDATE database_ha_nodes SET state = 'streaming', last_sync_at = now() \
         WHERE service_id = $1 AND server_id = $2",
    )
    .bind(redis_id)
    .bind(peer_id)
    .execute(&pool)
    .await
    .unwrap();

    // Promote standby on Redis to Primary 2.
    let (status, promoted) = authed_json(
        &app,
        "POST",
        &format!("/api/v1/services/{redis_id}/database-ha/promote"),
        &cookie,
        &csrf,
        Some(json!({ "target_server_id": peer_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        promoted["primary_server_id"].as_str().unwrap(),
        peer_id.to_string()
    );

    // Now that Primary 2 owns Redis, hitting service-db-tunnel on Primary 1 returns 503 with x-dymini-not-db-host.
    let wrong_host = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/cluster/service-db-tunnel/{redis_id}"))
                .header(header::AUTHORIZATION, format!("Bearer {peer_bridge_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_host.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        wrong_host
            .headers()
            .get("x-dymini-not-db-host")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    // Cluster settings endpoint can toggle auto_database_ha and auto_database_ha_failover.
    let (status, settings) = authed_json(
        &app,
        "PATCH",
        "/api/v1/cluster/settings",
        &cookie,
        &csrf,
        Some(json!({ "auto_database_ha": false, "auto_database_ha_failover": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["auto_database_ha"], false);
    assert_eq!(settings["auto_database_ha_failover"], true);

    // Extracted Compose databases (`adopted: true`) are also eligible for parallel HA
    // and auto-convert when auto_database_ha is re-enabled.
    let extracted_pg_id: Uuid = sqlx::query_scalar(
        "INSERT INTO services (environment_id, server_id, name, kind, status, spec, source_type) \
         VALUES ($1, $2, 'extracted-compose-pg', 'database', 'running', $3, 'database') RETURNING id",
    )
    .bind(env_id)
    .bind(local_id)
    .bind(json!({
        "engine": "postgres",
        "version": "16.4",
        "image": "postgres:16-alpine",
        "database": "knotree",
        "username": "postgres",
        "container": "knotree-api-abc123-postgres-1",
        "volume": "knotree-api-abc123_pgdata",
        "data_directory": "/var/lib/postgresql/data",
        "port": 5432,
        "adopted": true
    }))
    .fetch_one(&pool)
    .await
    .unwrap();

    let (status, settings_on) = authed_json(
        &app,
        "PATCH",
        "/api/v1/cluster/settings",
        &cookie,
        &csrf,
        Some(json!({ "auto_database_ha": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings_on["auto_converted_count"], 1);

    let (status, ext_ha) = authed_json(
        &app,
        "GET",
        &format!("/api/v1/services/{extracted_pg_id}/database-ha"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ext_ha["ha_enabled"], true);
    assert_eq!(ext_ha["ha_mode"], "auto");
    assert_eq!(ext_ha["eligible"], true);
    assert_eq!(
        ext_ha["read_replica_host"],
        "knotree-api-abc123-postgres-1-replica"
    );
    assert_eq!(ext_ha["ha_transition_state"], "converting");

    // 1. Successful transition: when primary is ready and standby is streaming, transition becomes `active`.
    sqlx::query(
        "UPDATE database_ha_nodes SET state = 'streaming', last_sync_at = now() \
         WHERE service_id = $1 AND server_id = $2",
    )
    .bind(extracted_pg_id)
    .bind(peer_id)
    .execute(&pool)
    .await
    .unwrap();
    let rolled = dymini_panel_server::database_ha::evaluate_ha_transitions(&state)
        .await
        .unwrap();
    assert_eq!(rolled, 0);
    let (status, ext_active) = authed_json(
        &app,
        "GET",
        &format!("/api/v1/services/{extracted_pg_id}/database-ha"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ext_active["ha_transition_state"], "active");

    // 2. Automatic zero-downtime rollback on failure: re-enable Postgres HA (`converting`),
    // simulate a primary error, and verify automatic rollback to standalone single-database mode.
    let (status, pg_re_enabled) = authed_json(
        &app,
        "PATCH",
        &format!("/api/v1/services/{pg_id}/database-ha"),
        &cookie,
        &csrf,
        Some(json!({ "ha_enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pg_re_enabled["ha_transition_state"], "converting");

    sqlx::query(
        "UPDATE database_ha_nodes SET state = 'error', last_error = 'wal_level is minimal' \
         WHERE service_id = $1 AND server_id = $2",
    )
    .bind(pg_id)
    .bind(local_id)
    .execute(&pool)
    .await
    .unwrap();

    let rolled = dymini_panel_server::database_ha::evaluate_ha_transitions(&state)
        .await
        .unwrap();
    assert_eq!(rolled, 1);

    let (status, pg_rolled) = authed_json(
        &app,
        "GET",
        &format!("/api/v1/services/{pg_id}/database-ha"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pg_rolled["ha_enabled"], false);
    assert_eq!(pg_rolled["ha_mode"], "standalone");
    assert_eq!(pg_rolled["ha_opt_out"], true);
    assert_eq!(pg_rolled["ha_transition_state"], "rolled_back");
    assert!(pg_rolled["ha_last_error"]
        .as_str()
        .unwrap()
        .contains("wal_level is minimal"));
    assert!(pg_rolled["ha_rolled_back_at"].is_string());

    // Standby row is left in `stopped` state so peer node cleans up its replica & bridge containers.
    let standby_state: String = sqlx::query_scalar(
        "SELECT state FROM database_ha_nodes WHERE service_id = $1 AND server_id = $2",
    )
    .bind(pg_id)
    .bind(peer_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(standby_state, "stopped");

    // Auto-enabler does NOT re-loop on a rolled-back database.
    let converted_after_rb = dymini_panel_server::database_ha::auto_enable_for_cluster(&state)
        .await
        .unwrap();
    assert_eq!(converted_after_rb, 0);

    // 3. Automatic rollback on conversion timeout: retry Postgres HA, backdate start timestamp,
    // and verify timeout triggers rollback to standalone.
    let (status, pg_retry) = authed_json(
        &app,
        "PATCH",
        &format!("/api/v1/services/{pg_id}/database-ha"),
        &cookie,
        &csrf,
        Some(json!({ "ha_enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pg_retry["ha_transition_state"], "converting");
    assert!(pg_retry["ha_last_error"].is_null());

    sqlx::query(
        "UPDATE services SET ha_transition_started_at = now() - INTERVAL '10 minutes' WHERE id = $1",
    )
    .bind(pg_id)
    .execute(&pool)
    .await
    .unwrap();
    let rolled_timeout = dymini_panel_server::database_ha::evaluate_ha_transitions(&state)
        .await
        .unwrap();
    assert_eq!(rolled_timeout, 1);

    let (status, pg_timed_out) = authed_json(
        &app,
        "GET",
        &format!("/api/v1/services/{pg_id}/database-ha"),
        &cookie,
        &csrf,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pg_timed_out["ha_enabled"], false);
    assert_eq!(pg_timed_out["ha_transition_state"], "rolled_back");
    assert!(pg_timed_out["ha_last_error"]
        .as_str()
        .unwrap()
        .contains("timed out"));
}
