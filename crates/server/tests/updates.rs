//! Self-update: release discovery and verification against a local fake GitHub
//! API with real minisign signatures, update settings and access rules, and an
//! agent binary update over a real agent session.
//!
//! Replacing the panel container needs Docker and runs in the live drill, not
//! here; these tests check that the panel refuses to try when it cannot.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use dymini_panel_core::{sha256_hex, ReleaseImages, ReleaseManifest, RELEASE_FORMAT};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("dymini-panel-updates-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Signer {
    public: String,
    secret: minisign::SecretKey,
}

impl Signer {
    fn new() -> Self {
        let pair = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .unwrap();
        Self {
            public: pair.pk.to_base64(),
            secret: pair.sk,
        }
    }

    fn sign(&self, data: &[u8]) -> Vec<u8> {
        minisign::sign(None, &self.secret, data, None, None)
            .unwrap()
            .into_string()
            .into_bytes()
    }
}

/// Releases and their asset bytes, served like the GitHub API.
#[derive(Default)]
struct FakeGithub {
    releases: Vec<Value>,
    assets: HashMap<String, Vec<u8>>,
}

type Shared = Arc<Mutex<FakeGithub>>;

impl FakeGithub {
    fn publish(&mut self, base: &str, tag: &str, prerelease: bool, files: Vec<(&str, Vec<u8>)>) {
        let assets: Vec<Value> = files
            .iter()
            .map(|(name, bytes)| {
                json!({
                    "name": name,
                    "size": bytes.len(),
                    "browser_download_url": format!("{base}/download/{tag}/{name}"),
                })
            })
            .collect();
        for (name, bytes) in files {
            self.assets.insert(format!("{tag}/{name}"), bytes);
        }
        self.releases.retain(|release| release["tag_name"] != tag);
        self.releases.push(json!({
            "tag_name": tag,
            "name": format!("Dymini Panel {tag}"),
            "body": format!("Notes for {tag}"),
            "draft": false,
            "prerelease": prerelease,
            "published_at": "2026-10-01T00:00:00Z",
            "html_url": format!("https://github.com/acme/dymini-panel/releases/tag/{tag}"),
            "assets": assets,
        }));
    }
}

fn manifest(version: &str) -> ReleaseManifest {
    let digest = "ab".repeat(32);
    ReleaseManifest {
        format: RELEASE_FORMAT.into(),
        version: version.into(),
        images: ReleaseImages {
            panel: format!("ghcr.io/acme/dymini-panel:{version}@sha256:{digest}"),
            cache: format!("ghcr.io/acme/dymini-panel-cache:{version}@sha256:{digest}"),
            edge: None,
        },
        agents: Default::default(),
    }
}

/// `SHA256SUMS`, its signature, and `release.json` for `body`.
fn signed_assets_with_raw(signer: &Signer, body: Vec<u8>) -> Vec<(&'static str, Vec<u8>)> {
    let sums = format!("{}  release.json\n", sha256_hex(&body)).into_bytes();
    let signature = signer.sign(&sums);
    vec![
        ("SHA256SUMS", sums),
        ("SHA256SUMS.minisig", signature),
        ("release.json", body),
    ]
}

/// `SHA256SUMS`, its signature, and `release.json` for `version`.
fn signed_assets(signer: &Signer, version: &str) -> Vec<(&'static str, Vec<u8>)> {
    signed_assets_with_raw(
        signer,
        serde_json::to_vec_pretty(&manifest(version)).unwrap(),
    )
}

fn manifest_with_edge(version: &str) -> ReleaseManifest {
    let digest = "ab".repeat(32);
    let mut m = manifest(version);
    m.images.edge = Some(format!(
        "ghcr.io/acme/dymini-panel:edge-{version}@sha256:{digest}"
    ));
    m
}

async fn start_github() -> (String, Shared) {
    async fn releases(
        State(shared): State<Shared>,
        UrlPath((owner, repo)): UrlPath<(String, String)>,
    ) -> axum::response::Response {
        if (owner.as_str(), repo.as_str()) != ("acme", "dymini-panel") {
            return StatusCode::NOT_FOUND.into_response();
        }
        let list = shared.lock().unwrap().releases.clone();
        axum::Json(list).into_response()
    }
    async fn release_by_tag(
        State(shared): State<Shared>,
        UrlPath((owner, repo, tag)): UrlPath<(String, String, String)>,
    ) -> axum::response::Response {
        if (owner.as_str(), repo.as_str()) != ("acme", "dymini-panel") {
            return StatusCode::NOT_FOUND.into_response();
        }
        let found = shared
            .lock()
            .unwrap()
            .releases
            .iter()
            .find(|release| release["tag_name"] == tag)
            .cloned();
        match found {
            Some(release) => axum::Json(release).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }
    async fn download(
        State(shared): State<Shared>,
        UrlPath((tag, name)): UrlPath<(String, String)>,
    ) -> axum::response::Response {
        match shared.lock().unwrap().assets.get(&format!("{tag}/{name}")) {
            Some(bytes) => bytes.clone().into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }
    let shared: Shared = Arc::default();
    let app = axum::Router::new()
        .route(
            "/repos/{owner}/{repo}/releases",
            axum::routing::get(releases),
        )
        .route(
            "/repos/{owner}/{repo}/releases/tags/{tag}",
            axum::routing::get(release_by_tag),
        )
        .route("/download/{tag}/{name}", axum::routing::get(download))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), shared)
}

struct Panel {
    state: dymini_panel_server::AppState,
    router: axum::Router,
    owner: (String, String),
    viewer: (String, String),
    _dir: TempDir,
}

struct Reply {
    status: StatusCode,
    body: Value,
}

async fn send(
    router: &axum::Router,
    method: &str,
    path: &str,
    session: Option<&(String, String)>,
    body: Option<Value>,
) -> (Reply, axum::http::HeaderMap) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some((cookie, csrf)) = session {
        builder = builder
            .header("cookie", format!("dymini_panel_session={cookie}"))
            .header("x-csrf-token", csrf);
    }
    let request = match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        Reply {
            status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        },
        headers,
    )
}

fn session(reply: &Reply, headers: &axum::http::HeaderMap) -> (String, String) {
    let cookie = headers
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .and_then(|v| v.strip_prefix("dymini_panel_session="))
        .unwrap()
        .to_owned();
    (
        cookie,
        reply.body["csrf_token"].as_str().unwrap().to_owned(),
    )
}

impl Panel {
    async fn start(pool: PgPool, github: &str, public_key: &str, extra: &[(&str, String)]) -> Self {
        let dir = TempDir::new();
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://localhost/dymini-panel".into());
        let mut vars = HashMap::from([
            ("DATABASE_URL".to_owned(), url),
            ("DYMINI_PANEL_MASTER_KEY".to_owned(), "dd".repeat(32)),
            (
                "DYMINI_PANEL_SETUP_TOKEN".to_owned(),
                "test-setup-token".into(),
            ),
            ("DYMINI_PANEL_COOKIE_SECURE".to_owned(), "false".to_owned()),
            (
                "DYMINI_PANEL_DATA_DIR".to_owned(),
                dir.path().display().to_string(),
            ),
            ("DYMINI_PANEL_UPDATE_API_URL".to_owned(), github.to_owned()),
            (
                "DYMINI_PANEL_UPDATE_PUBKEY".to_owned(),
                public_key.to_owned(),
            ),
            ("DYMINI_PANEL_UPDATE_CHECK_SECS".to_owned(), "0".to_owned()),
            (
                "DYMINI_PANEL_DOCKER_SOCKET".to_owned(),
                dir.path().join("no-docker.sock").display().to_string(),
            ),
            (
                "DYMINI_PANEL_DIST_DIR".to_owned(),
                dir.path().join("dist").display().to_string(),
            ),
        ]);
        for (key, value) in extra {
            vars.insert((*key).to_owned(), value.clone());
        }
        let config = dymini_panel_server::Config::from_map(&vars, |_| unreachable!()).unwrap();
        let state = dymini_panel_server::AppState::new(pool.clone(), config);
        let router = dymini_panel_server::router(state.clone());
        sqlx::query("UPDATE panel_settings SET github_repo = 'acme/dymini-panel'")
            .execute(&pool)
            .await
            .unwrap();
        let (created, headers) = send(
            &router,
            "POST",
            "/api/v1/setup",
            None,
            Some(json!({
                "setup_token": "test-setup-token",
                "email": "owner@example.com",
                "password": "correct-horse-battery",
                "display_name": "Owner"
            })),
        )
        .await;
        assert_eq!(created.status, StatusCode::OK);
        let owner = session(&created, &headers);
        let (made, _) = send(
            &router,
            "POST",
            "/api/v1/users",
            Some(&owner),
            Some(json!({
                "email": "viewer@example.com",
                "password": "viewer-password-ok",
                "role": "viewer"
            })),
        )
        .await;
        assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
        let (login, headers) = send(
            &router,
            "POST",
            "/api/v1/login",
            None,
            Some(json!({ "email": "viewer@example.com", "password": "viewer-password-ok" })),
        )
        .await;
        let viewer = session(&login, &headers);
        Self {
            state,
            router,
            owner,
            viewer,
            _dir: dir,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        send(&self.router, method, path, Some(&self.owner), body)
            .await
            .0
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn release_checks_verify_signatures_and_follow_the_channel(pool: PgPool) {
    let (github, fake) = start_github().await;
    let signer = Signer::new();
    {
        let mut fake = fake.lock().unwrap();
        fake.publish(&github, "v0.0.9", false, signed_assets(&signer, "0.0.9"));
        fake.publish(&github, "v9.1.0", false, signed_assets(&signer, "9.1.0"));
        fake.publish(
            &github,
            "v9.2.0-rc.1",
            true,
            signed_assets(&signer, "9.2.0-rc.1"),
        );
    }
    let panel = Panel::start(pool.clone(), &github, &signer.public, &[]).await;

    let overview = panel.call("GET", "/api/v1/system/updates", None).await;
    assert_eq!(overview.status, StatusCode::OK, "{}", overview.body);
    assert_eq!(overview.body["current_version"], dymini_panel_core::VERSION);
    assert_eq!(overview.body["channel"], "stable");
    assert_eq!(overview.body["signing_key"], true);
    assert_eq!(overview.body["last_check"], Value::Null);
    let blocker = overview.body["apply_blocker"].as_str().unwrap();
    assert!(blocker.contains("Docker is not reachable"), "{blocker}");

    let check = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(check.status, StatusCode::OK, "{}", check.body);
    assert_eq!(check.body["latest"]["version"], "9.1.0");
    assert_eq!(check.body["latest"]["notes"], "Notes for v9.1.0");
    assert_eq!(check.body["pending"].as_array().unwrap().len(), 1);
    assert_eq!(check.body["pending"][0]["version"], "9.1.0");
    assert_eq!(check.body["verified"], true, "{}", check.body);
    assert_eq!(check.body["error"], Value::Null);
    assert!(check.body.get("manifest").is_none());
    let stored = panel.call("GET", "/api/v1/system/updates", None).await;
    assert_eq!(stored.body["last_check"]["latest"]["version"], "9.1.0");
    assert!(stored.body["last_check"].get("manifest").is_none());

    let invalid = panel
        .call(
            "PUT",
            "/api/v1/system/updates/settings",
            Some(json!({ "channel": "nightly", "auto_update": false })),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    let invalid = panel
        .call(
            "PUT",
            "/api/v1/system/updates/settings",
            Some(json!({ "channel": "stable", "auto_update": true, "maintenance_window": "2am" })),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    let saved = panel
        .call(
            "PUT",
            "/api/v1/system/updates/settings",
            Some(json!({
                "channel": "prerelease",
                "auto_update": true,
                "maintenance_window": "02:00-05:00"
            })),
        )
        .await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert_eq!(saved.body["channel"], "prerelease");
    assert_eq!(saved.body["auto_update"], true);
    assert_eq!(saved.body["maintenance_window"], "02:00-05:00");

    let check = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(check.body["latest"]["version"], "9.2.0-rc.1");
    assert_eq!(check.body["verified"], true, "{}", check.body);

    // A tampered manifest no longer matches the signed checksum list.
    fake.lock().unwrap().assets.insert(
        "v9.2.0-rc.1/release.json".into(),
        serde_json::to_vec(&manifest("9.2.0-rc.1")).unwrap(),
    );
    let check = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(check.body["verified"], false);
    assert!(
        check.body["error"].as_str().unwrap().contains("checksum"),
        "{}",
        check.body
    );

    // A release signed by another key is refused.
    let other = Signer::new();
    fake.lock().unwrap().publish(
        &github,
        "v9.2.0-rc.1",
        true,
        signed_assets(&other, "9.2.0-rc.1"),
    );
    let check = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(check.body["verified"], false);
    assert!(
        check.body["error"]
            .as_str()
            .unwrap()
            .contains("signing key"),
        "{}",
        check.body
    );

    // A manifest for a different version than its tag is refused.
    fake.lock().unwrap().publish(
        &github,
        "v9.2.0-rc.1",
        true,
        signed_assets(&signer, "9.1.0"),
    );
    let check = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(check.body["verified"], false);
    assert!(
        check.body["error"]
            .as_str()
            .unwrap()
            .contains("release is 9.2.0-rc.1"),
        "{}",
        check.body
    );

    // Applying needs the panel to run in its container; here Docker is absent.
    let apply = panel
        .call("POST", "/api/v1/system/updates/apply", None)
        .await;
    assert_eq!(apply.status, StatusCode::CONFLICT, "{}", apply.body);
    assert_eq!(
        apply.body["error"]["code"], "update_unavailable",
        "{}",
        apply.body
    );
    let history: i64 = sqlx::query_scalar("SELECT count(*) FROM update_history")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(history, 0);

    // Viewers cannot see or change updates; anonymous callers are not signed in.
    for (method, path) in [
        ("GET", "/api/v1/system/updates"),
        ("POST", "/api/v1/system/updates/check"),
        ("POST", "/api/v1/system/updates/apply"),
        ("POST", "/api/v1/system/updates/components"),
        (
            "POST",
            "/api/v1/system/updates/primaries/00000000-0000-0000-0000-000000000001",
        ),
    ] {
        let (denied, _) = send(&panel.router, method, path, Some(&panel.viewer), None).await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
        let (anonymous, _) = send(&panel.router, method, path, None, None).await;
        assert_eq!(
            anonymous.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }
    let audited: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'panel.update_settings'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audited, 1);
    drop(panel.state);
}

#[sqlx::test(migrations = "./migrations")]
async fn release_checks_without_a_signing_key_cannot_verify(pool: PgPool) {
    let (github, fake) = start_github().await;
    let signer = Signer::new();
    fake.lock()
        .unwrap()
        .publish(&github, "v9.1.0", false, signed_assets(&signer, "9.1.0"));
    let panel = Panel::start(pool, &github, "", &[]).await;
    let check = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(check.body["latest"]["version"], "9.1.0");
    assert_eq!(check.body["verified"], false);
    assert!(check.body["error"]
        .as_str()
        .unwrap()
        .contains("no release signing key"));
    let overview = panel.call("GET", "/api/v1/system/updates", None).await;
    assert_eq!(overview.body["signing_key"], false);
    assert!(overview.body["apply_blocker"]
        .as_str()
        .unwrap()
        .contains("signing key"));

    // A failing API is reported in the check, not as an error response.
    sqlx::query("UPDATE panel_settings SET github_repo = 'acme/missing'")
        .execute(&panel.state.pool)
        .await
        .unwrap();
    let missing = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(missing.status, StatusCode::OK);
    assert_eq!(missing.body["latest"], Value::Null);
    assert!(
        missing.body["error"].as_str().unwrap().contains("404"),
        "{}",
        missing.body
    );
}

fn agent_script(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho dymini-panel-agent {version}\n").into_bytes()
}

#[sqlx::test(migrations = "./migrations")]
async fn outdated_agents_receive_the_bundled_binary_and_reconnect(pool: PgPool) {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let (github, _fake) = start_github().await;
    let signer = Signer::new();
    let agent_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent_port = agent_listener.local_addr().unwrap().port();
    let panel = Panel::start(
        pool.clone(),
        &github,
        &signer.public,
        &[(
            "DYMINI_PANEL_AGENT_URL",
            format!("https://127.0.0.1:{agent_port}"),
        )],
    )
    .await;
    tokio::spawn(dymini_panel_server::serve_agents(
        panel.state.clone(),
        agent_listener,
    ));
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr: SocketAddr = http.local_addr().unwrap();
    let app = panel.router.clone();
    tokio::spawn(async move {
        axum::serve(
            http,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap()
    });

    // The binary the panel image would bundle for this machine's agent.
    let dist = panel.state.config.dist_dir.clone();
    std::fs::create_dir_all(&dist).unwrap();
    let target = dymini_panel_agent::update::target();
    let bundled = agent_script(dymini_panel_core::VERSION);
    let file = dist.join(format!("dymini-panel-agent-{target}"));
    std::fs::write(&file, &bundled).unwrap();
    std::fs::write(
        file.with_extension("sha256"),
        format!("{}  dymini-panel-agent-{target}\n", sha256_hex(&bundled)),
    )
    .unwrap();

    let created = panel
        .call(
            "POST",
            "/api/v1/servers",
            Some(json!({ "name": "edge-1", "kind": "remote" })),
        )
        .await;
    let server_id: Uuid = created.body["id"].as_str().unwrap().parse().unwrap();
    let token = created.body["join_token"].as_str().unwrap();
    let agent_dir = TempDir::new();
    let data_dir = agent_dir.path().join("agent");
    let identity =
        dymini_panel_agent::enroll(&format!("http://{http_addr}"), token, None, &data_dir)
            .await
            .unwrap();

    // The agent's own executable, as installed on a server.
    let binary = agent_dir.path().join("dymini-panel-agent");
    std::fs::write(&binary, agent_script("0.0.1")).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (restart_tx, mut restart_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let start = |identity: dymini_panel_agent::Identity| {
        let restart = restart_tx.clone();
        let options = dymini_panel_agent::RunOptions {
            builder: None,
            identity,
            data_dir: data_dir.clone(),
            stats_interval: Duration::from_secs(60),
            self_update: Some(dymini_panel_agent::SelfUpdate {
                binary: binary.clone(),
                data_dir: data_dir.clone(),
                restart: Arc::new(move || {
                    let _ = restart.send(());
                }),
                grace: Duration::from_secs(30),
            }),
        };
        let node_dir = agent_dir.path().join("node");
        std::fs::create_dir_all(&node_dir).unwrap();
        let driver: Arc<dyn dymini_panel_core::NodeDriver> =
            Arc::new(dymini_panel_node::LocalDriver::connect(
                &node_dir,
                Some(&node_dir.join("no-docker.sock")),
            ));
        tokio::spawn(dymini_panel_agent::run_with(
            options,
            driver,
            Arc::new(dymini_panel_agent::Buffer::default()),
            std::future::pending(),
        ))
    };
    let first = start(identity.clone());
    let online = async {
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM servers WHERE id = $1")
                .bind(server_id)
                .fetch_one(&pool)
                .await
                .unwrap();
            if status == "online" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), online)
        .await
        .unwrap();

    // Nothing to do while the agent reports the panel's version.
    let idle = panel
        .call("POST", "/api/v1/system/updates/components", None)
        .await;
    assert_eq!(idle.status, StatusCode::ACCEPTED, "{}", idle.body);
    assert_eq!(idle.body["queued"], 0);

    sqlx::query("UPDATE servers SET agent_version = '0.0.1' WHERE id = $1")
        .bind(server_id)
        .execute(&pool)
        .await
        .unwrap();
    let overview = panel.call("GET", "/api/v1/system/updates", None).await;
    let edge = overview.body["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["server_name"] == "edge-1")
        .unwrap()
        .clone();
    assert_eq!(edge["agent_outdated"], true, "{edge}");
    assert_eq!(edge["online"], true);

    let queued = panel
        .call("POST", "/api/v1/system/updates/components", None)
        .await;
    assert_eq!(queued.status, StatusCode::ACCEPTED, "{}", queued.body);
    assert_eq!(queued.body["queued"], 1);

    // The agent installs the binary and asks to be restarted.
    tokio::time::timeout(Duration::from_secs(30), restart_rx.recv())
        .await
        .expect("agent asked to restart")
        .unwrap();
    assert_eq!(std::fs::read(&binary).unwrap(), bundled);
    assert_eq!(
        std::fs::read(dymini_panel_agent::update::previous_path(&binary)).unwrap(),
        agent_script("0.0.1")
    );
    assert!(data_dir.join(dymini_panel_agent::update::MARKER).exists());
    first.abort();
    let _second = start(identity);

    let finished = async {
        loop {
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT status, logs FROM update_history WHERE component = 'agent' AND status <> 'running'",
            )
            .fetch_optional(&pool)
            .await
            .unwrap();
            if let Some(row) = row {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    let (status, logs) = tokio::time::timeout(Duration::from_secs(60), finished)
        .await
        .unwrap();
    assert_eq!(status, "succeeded", "{logs}");
    assert!(logs.contains("sha256"), "{logs}");
    let marker_cleared = async {
        while data_dir.join(dymini_panel_agent::update::MARKER).exists() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), marker_cleared)
        .await
        .expect("watchdog confirmed the update");

    let overview = panel.call("GET", "/api/v1/system/updates", None).await;
    let history = overview.body["history"].as_array().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["component"], "agent");
    assert_eq!(history[0]["server_name"], "edge-1");
    assert_eq!(history[0]["from_version"], "0.0.1");
    assert_eq!(history[0]["to_version"], dymini_panel_core::VERSION);
}

#[sqlx::test(migrations = "./migrations")]
async fn target_edge_image_backfills_missing_edge_from_signed_running_release(pool: PgPool) {
    let (github, fake) = start_github().await;
    let signer = Signer::new();
    let current = dymini_panel_core::VERSION;
    let full = manifest_with_edge(current);
    let expected_edge = full.images.edge.clone().unwrap();
    fake.lock().unwrap().publish(
        &github,
        &format!("v{current}"),
        false,
        signed_assets_with_raw(&signer, serde_json::to_vec_pretty(&full).unwrap()),
    );
    let panel = Panel::start(pool.clone(), &github, &signer.public, &[]).await;

    // Simulate an upgrade written by an older panel that stripped `images.edge`.
    let legacy_manifest = serde_json::to_value(manifest(current)).unwrap();
    sqlx::query(
        "INSERT INTO update_history (component, from_version, to_version, status, logs, manifest) \
         VALUES ('panel', '0.23.0', $1, 'succeeded', '', $2)",
    )
    .bind(current)
    .bind(legacy_manifest)
    .execute(&pool)
    .await
    .unwrap();

    let resolved = dymini_panel_server::target_edge_image(&panel.state)
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some(expected_edge.as_str()));

    let stored: Value = sqlx::query_scalar(
        "SELECT manifest FROM update_history WHERE component = 'panel' AND to_version = $1 LIMIT 1",
    )
    .bind(current)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored["images"]["edge"], expected_edge);

    // Subsequent resolution succeeds from DB even when GitHub is empty.
    {
        let mut fake = fake.lock().unwrap();
        fake.releases.clear();
        fake.assets.clear();
    }
    let cached = dymini_panel_server::target_edge_image(&panel.state)
        .await
        .unwrap();
    assert_eq!(cached.as_deref(), Some(expected_edge.as_str()));
}

#[sqlx::test(migrations = "./migrations")]
async fn target_edge_image_rejects_running_release_signed_by_wrong_key(pool: PgPool) {
    let (github, fake) = start_github().await;
    let trusted = Signer::new();
    let untrusted = Signer::new();
    let current = dymini_panel_core::VERSION;
    let full = manifest_with_edge(current);
    fake.lock().unwrap().publish(
        &github,
        &format!("v{current}"),
        false,
        signed_assets_with_raw(&untrusted, serde_json::to_vec_pretty(&full).unwrap()),
    );
    let panel = Panel::start(pool, &github, &trusted.public, &[]).await;

    let resolved = dymini_panel_server::target_edge_image(&panel.state)
        .await
        .unwrap();
    assert_eq!(resolved, None);
}

#[sqlx::test(migrations = "./migrations")]
async fn release_check_preserves_unknown_manifest_fields_and_hides_raw_manifest(pool: PgPool) {
    let (github, fake) = start_github().await;
    let signer = Signer::new();
    let digest = "cd".repeat(32);
    let raw = serde_json::to_vec_pretty(&json!({
        "format": RELEASE_FORMAT,
        "version": "9.1.0",
        "images": {
            "panel": format!("ghcr.io/acme/dymini-panel:9.1.0@sha256:{digest}"),
            "cache": format!("ghcr.io/acme/dymini-panel-cache:9.1.0@sha256:{digest}"),
            "future_component": format!("ghcr.io/acme/future:9.1.0@sha256:{digest}"),
        },
        "agents": {}
    }))
    .unwrap();
    fake.lock().unwrap().publish(
        &github,
        "v9.1.0",
        false,
        signed_assets_with_raw(&signer, raw),
    );
    let panel = Panel::start(pool, &github, &signer.public, &[]).await;

    let check = dymini_panel_server::check_for_update(&panel.state)
        .await
        .unwrap();
    assert!(check.verified);
    assert_eq!(
        check.raw_manifest.unwrap()["images"]["future_component"],
        format!("ghcr.io/acme/future:9.1.0@sha256:{digest}")
    );

    let reply = panel
        .call("POST", "/api/v1/system/updates/check", None)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.get("manifest").is_none());
    assert!(reply.body.get("raw_manifest").is_none());
}

#[sqlx::test(migrations = "./migrations")]
async fn selected_primary_only_claims_its_own_verified_update(pool: PgPool) {
    use dymini_panel_server::process_primary_update;
    let (github, fake) = start_github().await;
    let signer = Signer::new();
    let version = dymini_panel_core::VERSION;
    fake.lock().unwrap().publish(
        &github,
        &format!("v{version}"),
        false,
        signed_assets(&signer, version),
    );
    let panel = Panel::start(pool.clone(), &github, &signer.public, &[]).await;
    let here: Uuid = sqlx::query_scalar(
        "INSERT INTO servers(name,kind,status,cluster_version,last_heartbeat_at)
        VALUES ('dashboard','local','online','0.29.0',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    panel.state.set_self_server_id(here);
    let peer: Uuid = sqlx::query_scalar(
        "INSERT INTO servers(name,kind,status,cluster_version,last_heartbeat_at)
        VALUES ('edge-1','primary','online','0.29.0',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let url = format!("/api/v1/system/updates/primaries/{peer}");
    let overview = panel.call("GET", "/api/v1/system/updates", None).await;
    let node = overview.body["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["server_name"] == "edge-1")
        .unwrap();
    assert_eq!(node["panel_outdated"], true);
    assert_eq!(node["bootstrap_required"], true);
    assert_eq!(node["online"], true);
    assert!(node["cache_image"].is_null());
    assert_eq!(
        panel
            .call(
                "POST",
                &format!("/api/v1/system/updates/primaries/{here}"),
                None
            )
            .await
            .status,
        StatusCode::CONFLICT
    );
    for (kind, status, v, age) in [
        ("remote", "online", "0.29.0", 0),
        ("primary", "offline", "0.29.0", 0),
        ("primary", "online", "0.29.0", 90),
        ("primary", "online", version, 0),
        ("primary", "online", "99.0.0", 0),
        ("primary", "online", "invalid", 0),
    ] {
        sqlx::query("UPDATE servers SET kind=$2,status=$3,cluster_version=$4,last_heartbeat_at=now()-make_interval(secs=>$5) WHERE id=$1")
            .bind(peer).bind(kind).bind(status).bind(v).bind(f64::from(age)).execute(&pool).await.unwrap();
        assert_eq!(
            panel.call("POST", &url, None).await.status,
            StatusCode::CONFLICT
        );
    }
    sqlx::query("UPDATE servers SET cluster_version='0.29.0' WHERE id=$1")
        .bind(peer)
        .execute(&pool)
        .await
        .unwrap();
    let reply = panel.call("POST", &url, None).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    let id: Uuid = reply.body["history_id"].as_str().unwrap().parse().unwrap();
    let cmd = reply.body["bootstrap_command"].as_str().unwrap();
    assert!(cmd.contains(&manifest(version).images.panel));
    assert!(cmd.ends_with(&format!("bootstrap-primary {id}")));
    assert_eq!(
        panel.call("POST", &url, None).await.status,
        StatusCode::CONFLICT
    );
    assert!(!process_primary_update(&panel.state, Some(id))
        .await
        .unwrap());
    panel.state.set_self_server_id(peer);
    assert!(!process_primary_update(&panel.state, Some(Uuid::new_v4()))
        .await
        .unwrap());
    // Docker is deliberately unavailable. The peer verifies and claims the job
    // before failing closed, with an actionable entry in shared history.
    assert!(process_primary_update(&panel.state, Some(id))
        .await
        .is_err());
    assert!(!process_primary_update(&panel.state, Some(id))
        .await
        .unwrap());
    let (status, logs, verified): (String, String, bool) = sqlx::query_as(
        "SELECT status,logs,manifest IS NOT NULL FROM update_history WHERE id=$1 AND server_id=$2",
    )
    .bind(id)
    .bind(peer)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(verified, "{logs}");
    assert_eq!(status, "failed");
    assert!(logs.contains("Docker"), "{logs}");

    // A native worker must request the target tag, not its own running version.
    let target = "9.9.0";
    fake.lock()
        .unwrap()
        .publish(&github, "v9.9.0", false, signed_assets(&signer, target));
    sqlx::query("UPDATE servers SET cluster_version=$2 WHERE id=$1")
        .bind(peer)
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    let insert="INSERT INTO update_history(component,server_id,from_version,to_version,status) VALUES ('panel',$1,$2,$3,'running') RETURNING id";
    let native: Uuid = sqlx::query_scalar(insert)
        .bind(peer)
        .bind(version)
        .bind(target)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(process_primary_update(&panel.state, None).await.is_err());
    let claimed: String =
        sqlx::query_scalar("SELECT manifest->>'version' FROM update_history WHERE id=$1")
            .bind(native)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(claimed, target);
    fake.lock().unwrap().publish(
        &github,
        "v9.9.1",
        false,
        signed_assets(&Signer::new(), "9.9.1"),
    );
    let invalid: Uuid = sqlx::query_scalar(insert)
        .bind(peer)
        .bind(version)
        .bind("9.9.1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(process_primary_update(&panel.state, None).await.is_err());
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT status='failed' AND manifest IS NULL FROM update_history WHERE id=$1"
    )
    .bind(invalid)
    .fetch_one(&pool)
    .await
    .unwrap());
}

#[cfg(unix)]
#[sqlx::test(migrations = "./migrations")]
async fn bootstrap_prepares_backup_and_hands_off_the_old_peer_version(pool: PgPool) {
    use axum::http::Uri;
    use axum::Json;

    let dir = TempDir::new();
    let socket = dir.path().join("docker.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let created = Arc::new(Mutex::new(None::<Value>));
    let capture = created.clone();
    let docker = axum::Router::new().fallback(move |uri: Uri, body: axum::body::Bytes| {
        let capture = capture.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/containers/dymini-panel/json") {
                Json(json!({"Config":{"Image":"panel:0.29.0"},"HostConfig":{}})).into_response()
            } else if path.ends_with("/images/create") {
                "{}\n".into_response()
            } else if path.ends_with("/containers/create") {
                *capture.lock().unwrap() = Some(serde_json::from_slice(&body).unwrap());
                Json(json!({"Id":"worker","Warnings":[]})).into_response()
            } else if path.ends_with("/containers/dymini-panel-updater/start") {
                StatusCode::NO_CONTENT.into_response()
            } else {
                (StatusCode::NOT_FOUND, Json(json!({"message":"not found"}))).into_response()
            }
        }
    });
    let task = tokio::spawn(async move { axum::serve(listener, docker).await.unwrap() });
    let (github, fake) = start_github().await;
    let signer = Signer::new();
    let target = dymini_panel_core::VERSION;
    fake.lock().unwrap().publish(
        &github,
        &format!("v{target}"),
        false,
        signed_assets(&signer, target),
    );
    let db: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(&db);
    let panel = Panel::start(
        pool.clone(),
        &github,
        &signer.public,
        &[
            ("DYMINI_PANEL_DOCKER_SOCKET", socket.display().to_string()),
            ("DATABASE_URL", url.to_string()),
        ],
    )
    .await;
    let peer: Uuid = sqlx::query_scalar(
        "INSERT INTO servers(name,kind,status,cluster_version,last_heartbeat_at)
        VALUES ('edge-2','primary','online','0.29.0',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let reply = panel
        .call(
            "POST",
            &format!("/api/v1/system/updates/primaries/{peer}"),
            None,
        )
        .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    let id: Uuid = reply.body["history_id"].as_str().unwrap().parse().unwrap();
    panel.state.set_self_server_id(peer);
    assert!(
        dymini_panel_server::process_primary_update(&panel.state, Some(id))
            .await
            .unwrap()
    );
    assert!(
        !dymini_panel_server::process_primary_update(&panel.state, Some(id))
            .await
            .unwrap()
    );
    task.abort();
    let container = created.lock().unwrap().take().unwrap();
    assert_eq!(container["Image"], manifest(target).images.panel);
    let command = container["Cmd"].as_array().unwrap();
    let flag = |key: &str| {
        command[command.iter().position(|v| v == key).unwrap() + 1]
            .as_str()
            .unwrap()
    };
    assert_eq!(command[0], "self-update");
    assert_eq!(flag("--from-version"), "0.29.0");
    assert_eq!(flag("--to-version"), target);
    assert_eq!(flag("--history"), id.to_string());
    assert!(Path::new(flag("--backup")).is_file());
}

/// Patch releases of the installed version are offered on their own, next to a
/// newer feature release, and can be automated separately.
#[sqlx::test(migrations = "./migrations")]
async fn security_updates_are_separate_from_feature_updates(pool: PgPool) {
    let current = dymini_panel_core::parse_version(dymini_panel_core::VERSION).unwrap();
    let patch = |n: u64| format!("{}.{}.{}", current.major, current.minor, current.patch + n);
    let feature = format!("{}.{}.0", current.major, current.minor + 1);
    let feature_patch = format!("{}.{}.1", current.major, current.minor + 1);
    let (github, fake) = start_github().await;
    let signer = Signer::new();
    let publish = |version: &str, signer: &Signer| {
        fake.lock().unwrap().publish(
            &github,
            &format!("v{version}"),
            false,
            signed_assets(signer, version),
        );
    };
    let panel = Panel::start(pool.clone(), &github, &signer.public, &[]).await;
    let check = || async {
        let reply = panel
            .call("POST", "/api/v1/system/updates/check", None)
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply.body
    };

    // Only features: nothing to offer on the security track.
    publish(&feature, &signer);
    let found = check().await;
    assert_eq!(found["latest"]["version"], feature);
    assert_eq!(found["latest"]["kind"], "feature");
    assert_eq!(found["security"], Value::Null);

    publish(&patch(1), &signer);
    publish(&patch(2), &signer);
    publish(&feature_patch, &signer);
    let found = check().await;
    assert_eq!(found["latest"]["version"], feature_patch);
    assert_eq!(found["latest"]["kind"], "feature");
    assert_eq!(found["pending"].as_array().unwrap().len(), 4);
    let security = &found["security"];
    assert_eq!(security["release"]["version"], patch(2));
    assert_eq!(security["release"]["kind"], "security");
    assert_eq!(security["pending"].as_array().unwrap().len(), 2);
    assert_eq!(security["verified"], true, "{security}");
    assert!(security.get("manifest").is_none());

    // Each track is verified on its own.
    publish(&patch(3), &Signer::new());
    let found = check().await;
    assert_eq!(found["verified"], true);
    assert_eq!(found["security"]["release"]["version"], patch(3));
    assert_eq!(found["security"]["verified"], false);

    // Leaving the new field out keeps the saved choice.
    let settings = "/api/v1/system/updates/settings";
    for (body, expected) in [
        (json!({ "channel": "stable", "auto_update": false }), false),
        (
            json!({ "channel": "stable", "auto_update": false, "auto_security_update": true }),
            true,
        ),
        (json!({ "channel": "stable", "auto_update": false }), true),
    ] {
        let saved = panel.call("PUT", settings, Some(body)).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        assert_eq!(saved.body["auto_update"], false);
        assert_eq!(saved.body["auto_security_update"], expected);
    }

    let apply = "/api/v1/system/updates/apply";
    let started = panel
        .call("POST", apply, Some(json!({ "track": "security" })))
        .await;
    assert_eq!(started.status, StatusCode::CONFLICT, "{}", started.body);
    let unknown = panel
        .call("POST", apply, Some(json!({ "track": "nightly" })))
        .await;
    assert!(unknown.status.is_client_error());
    assert_ne!(unknown.status, StatusCode::CONFLICT);
}
