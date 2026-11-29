//! Host health, disk usage and S3 destination statistics.
#![allow(dead_code)]

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

fn app(pool: PgPool) -> axum::Router {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://localhost/dymini-panel".into());
    let data_dir =
        std::env::temp_dir().join(format!("dymini-panel-console-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&data_dir).unwrap();
    let vars = HashMap::from([
        ("DATABASE_URL".into(), url),
        ("DYMINI_PANEL_MASTER_KEY".into(), "cc".repeat(32)),
        ("DYMINI_PANEL_SETUP_TOKEN".into(), "test-setup-token".into()),
        ("DYMINI_PANEL_COOKIE_SECURE".into(), "false".into()),
        (
            "DYMINI_PANEL_PUBLIC_URL".into(),
            "https://panel.example".into(),
        ),
        (
            "DYMINI_PANEL_DATA_DIR".into(),
            data_dir.display().to_string(),
        ),
    ]);
    let config = dymini_panel_server::Config::from_map(&vars, |_| unreachable!()).unwrap();
    dymini_panel_server::router(dymini_panel_server::AppState::new(pool, config))
}

struct Reply {
    status: StatusCode,
    body: Value,
    cookie: Option<String>,
}

enum Auth<'a> {
    None,
    Session(&'a str, &'a str),
    Bearer(&'a str),
}

async fn send(
    app: &axum::Router,
    method: &str,
    path: &str,
    auth: Auth<'_>,
    content_type: &str,
    body: Option<Vec<u8>>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    match auth {
        Auth::None => {}
        Auth::Session(cookie, csrf) => {
            builder = builder
                .header("cookie", format!("dymini_panel_session={cookie}"))
                .header("x-csrf-token", csrf);
        }
        Auth::Bearer(token) => builder = builder.header("authorization", format!("Bearer {token}")),
    }
    if body.is_some() {
        builder = builder.header("content-type", content_type);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.unwrap_or_default())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .and_then(|pair| pair.strip_prefix("dymini_panel_session="))
        .map(str::to_owned);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        cookie,
    }
}

struct Client {
    app: axum::Router,
    cookie: String,
    csrf: String,
}

impl Client {
    async fn owner(app: axum::Router) -> Self {
        let created = send(
            &app,
            "POST",
            "/api/v1/setup",
            Auth::None,
            "application/json",
            Some(
                json!({
                    "setup_token": "test-setup-token",
                    "email": "owner@example.com",
                    "password": "correct-horse-battery",
                    "display_name": "Owner"
                })
                .to_string()
                .into_bytes(),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::OK);
        Self {
            cookie: created.cookie.unwrap(),
            csrf: created.body["csrf_token"].as_str().unwrap().to_owned(),
            app,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        send(
            &self.app,
            method,
            path,
            Auth::Session(&self.cookie, &self.csrf),
            "application/json",
            body.map(|b| b.to_string().into_bytes()),
        )
        .await
    }

    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let reply = self.call(method, path, body).await;
        assert!(
            reply.status.is_success(),
            "{method} {path} -> {} {}",
            reply.status,
            reply.body
        );
        reply.body
    }

    async fn environment(&self, kind: &str) -> (String, String) {
        let server = self
            .ok(
                "POST",
                "/api/v1/servers",
                Some(json!({ "name": kind, "kind": kind })),
            )
            .await;
        let project = self
            .ok("POST", "/api/v1/projects", Some(json!({ "name": "data" })))
            .await;
        let environment = self
            .ok(
                "POST",
                &format!(
                    "/api/v1/projects/{}/environments",
                    project["id"].as_str().unwrap()
                ),
                Some(json!({ "name": "prod" })),
            )
            .await;
        (
            server["id"].as_str().unwrap().to_owned(),
            environment["id"].as_str().unwrap().to_owned(),
        )
    }

    /// An agent access token approved with `template`.
    async fn agent(&self, template: &str) -> String {
        let registered = send(
            &self.app,
            "POST",
            "/oauth/register",
            Auth::None,
            "application/json",
            Some(json!({"client_name": "Console test agent", "redirect_uris": ["http://127.0.0.1:9/callback"]}).to_string().into_bytes()),
        )
        .await;
        let client = registered.body["client_id"].as_str().unwrap().to_owned();
        let verifier = "v".repeat(64);
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let consent = self
            .call(
                "POST",
                "/api/v1/mcp/consent",
                Some(json!({
                    "client_id": client, "redirect_uri": "http://127.0.0.1:9/callback",
                    "code_challenge": challenge, "code_challenge_method": "S256",
                    "state": "console-state", "template": template
                })),
            )
            .await;
        assert_eq!(consent.status, StatusCode::OK, "{}", consent.body);
        let redirect = url::Url::parse(consent.body["redirect"].as_str().unwrap()).unwrap();
        let code = redirect
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let form = format!(
            "grant_type=authorization_code&code={code}&redirect_uri={}&client_id={client}&code_verifier={verifier}",
            percent_encoding::utf8_percent_encode("http://127.0.0.1:9/callback", percent_encoding::NON_ALPHANUMERIC)
        );
        let tokens = send(
            &self.app,
            "POST",
            "/oauth/token",
            Auth::None,
            "application/x-www-form-urlencoded",
            Some(form.into_bytes()),
        )
        .await;
        assert_eq!(tokens.status, StatusCode::OK, "{}", tokens.body);
        tokens.body["access_token"].as_str().unwrap().to_owned()
    }
}

async fn as_agent(
    app: &axum::Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Reply {
    send(
        app,
        method,
        path,
        Auth::Bearer(token),
        "application/json",
        body.map(|b| b.to_string().into_bytes()),
    )
    .await
}

fn code(reply: &Reply) -> &str {
    reply.body["error"]["code"].as_str().unwrap_or_default()
}

#[sqlx::test(migrations = "./migrations")]
async fn health_disk_and_s3_without_docker(pool: PgPool) {
    let client = Client::owner(app(pool.clone())).await;
    let (server_id, _) = client.environment("remote").await;

    let health = client.ok("GET", "/api/v1/system/health", None).await;
    assert!(health["servers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["server_id"] == server_id.as_str()));
    let server = client
        .ok("GET", &format!("/api/v1/servers/{server_id}/health"), None)
        .await;
    assert!(server["scanned_at"].is_null() && server["report"].is_null());
    let scanned = client
        .ok(
            "POST",
            &format!("/api/v1/servers/{server_id}/health/scan"),
            None,
        )
        .await;
    assert!(
        scanned["error"].as_str().unwrap().contains("not connected"),
        "{scanned}"
    );
    assert!(!scanned["scanned_at"].is_null());
    let bad = client
        .call(
            "GET",
            &format!("/api/v1/servers/{server_id}/disk-usage?path=../etc"),
            None,
        )
        .await;
    assert_eq!(code(&bad), "invalid_path");
    let missing = client
        .call(
            "GET",
            &format!("/api/v1/servers/{}/health", uuid::Uuid::new_v4()),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    let destination = client
        .ok(
            "POST",
            "/api/v1/s3-destinations",
            Some(json!({"name": "mock", "endpoint": "http://local.r2.internal", "region": "auto",
                "bucket": "b", "access_key_id": "AKIAEXAMPLE1234", "secret_access_key": "secret-key-value"})),
        )
        .await;
    let id = destination["id"].as_str().unwrap();
    let stats = client
        .ok("GET", &format!("/api/v1/s3-destinations/{id}/stats"), None)
        .await;
    assert_eq!(stats["stored_backups"], 0);
    assert_eq!(stats["daily"].as_array().unwrap().len(), 30);
    assert!(stats["success_ratio_30d"].is_null());
    let usage = client
        .ok("GET", &format!("/api/v1/s3-destinations/{id}/usage"), None)
        .await;
    assert_eq!(usage["objects"], 0);
    let listing = client
        .ok(
            "GET",
            &format!("/api/v1/s3-destinations/{id}/objects?prefix=dymini-panel/"),
            None,
        )
        .await;
    assert_eq!(listing["prefix"], "dymini-panel");
    let bad = client
        .call(
            "DELETE",
            &format!("/api/v1/s3-destinations/{id}/objects?key="),
            None,
        )
        .await;
    assert_eq!(code(&bad), "invalid_key");
}

#[sqlx::test(migrations = "./migrations")]
async fn docker_host_scan_reads_the_host(pool: PgPool) {
    let pool_for_check = pool.clone();
    if std::env::var("DYMINI_PANEL_DOCKER_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping: set DYMINI_PANEL_DOCKER_TESTS=1 to run the host scan");
        return;
    }
    let client = Client::owner(app(pool)).await;
    let pool = pool_for_check;
    let (server_id, _) = client.environment("local").await;
    let scanned = client
        .ok(
            "POST",
            &format!("/api/v1/servers/{server_id}/health/scan"),
            None,
        )
        .await;
    assert!(scanned["error"].is_null(), "{scanned}");
    let report = &scanned["report"];
    assert!(!report["os"]["id"].as_str().unwrap().is_empty(), "{report}");
    assert!(
        !report["filesystems"].as_array().unwrap().is_empty(),
        "{report}"
    );
    let usage = client
        .ok(
            "GET",
            &format!("/api/v1/servers/{server_id}/disk-usage?path=/etc"),
            None,
        )
        .await;
    assert_eq!(usage["entries"][0]["path"], "/etc", "{usage}");
    let summary = client.ok("GET", "/api/v1/system/health", None).await;
    assert!(summary["servers"][0]["os"].is_string(), "{summary}");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM host_probes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "finished probes are forgotten");
}
