//! Database console: settings, agent access policy, MCP scopes, and (with
//! `DYMINI_PANEL_DOCKER_TESTS=1`) real Postgres, MySQL and Redis containers.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use dymini_panel_core::NodeDriver;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

fn state(pool: PgPool) -> dymini_panel_server::AppState {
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
    dymini_panel_server::AppState::new(pool, config)
}

fn app(pool: PgPool) -> axum::Router {
    dymini_panel_server::router(state(pool))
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
async fn settings_policy_and_scopes_without_docker(pool: PgPool) {
    let client = Client::owner(app(pool.clone())).await;
    let (server_id, environment_id) = client.environment("remote").await;
    let created = client
        .call(
            "POST",
            &format!("/api/v1/environments/{environment_id}/databases"),
            Some(json!({ "name": "pg", "engine": "postgres", "version": "16", "server_id": server_id })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CONFLICT, "{}", created.body);
    let services = client
        .ok(
            "GET",
            &format!("/api/v1/environments/{environment_id}/services"),
            None,
        )
        .await;
    let id = services
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "pg")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let base = format!("/api/v1/services/{id}/db");

    let settings = client.ok("GET", &format!("{base}/settings"), None).await;
    assert_eq!(settings["agent_access"], "read");
    assert_eq!(settings["max_rows"], 500);
    assert_eq!(settings["timeout_secs"], 30);
    let invalid = client
        .call(
            "PUT",
            &format!("{base}/settings"),
            Some(json!({ "agent_access": "everything" })),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    let invalid = client
        .call(
            "PUT",
            &format!("{base}/settings"),
            Some(json!({ "max_rows": 0 })),
        )
        .await;
    assert_eq!(code(&invalid), "invalid_max_rows");
    let saved = client
        .ok(
            "PUT",
            &format!("{base}/settings"),
            Some(json!({ "agent_access": "off", "max_rows": 100 })),
        )
        .await;
    assert_eq!(saved["agent_access"], "off");
    assert_eq!(saved["max_rows"], 100);

    // People are not bound by the agent policy; the database simply has no container.
    let reply = client
        .call(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT 1" })),
        )
        .await;
    assert_eq!(code(&reply), "not_running", "{}", reply.body);

    let full = client.agent("full").await;
    let app = &client.app;
    let reply = as_agent(
        app,
        &full,
        "POST",
        &format!("{base}/query"),
        Some(json!({ "sql": "SELECT 1" })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(code(&reply), "agent_access_off");
    let reply = as_agent(app, &full, "GET", &format!("{base}/overview"), None).await;
    assert_eq!(
        code(&reply),
        "not_running",
        "statistics stay available when access is off"
    );
    let reply = as_agent(
        app,
        &full,
        "PUT",
        &format!("{base}/settings"),
        Some(json!({ "agent_access": "read" })),
    )
    .await;
    assert_eq!(code(&reply), "agent_cannot_raise_access");

    client
        .ok(
            "PUT",
            &format!("{base}/settings"),
            Some(json!({ "agent_access": "read" })),
        )
        .await;
    let reply = as_agent(
        app,
        &full,
        "POST",
        &format!("{base}/query"),
        Some(json!({ "sql": "SELECT 1" })),
    )
    .await;
    assert_eq!(code(&reply), "not_running");
    let reply = as_agent(
        app,
        &full,
        "POST",
        &format!("{base}/execute"),
        Some(json!({ "sql": "DELETE FROM t WHERE id = 1" })),
    )
    .await;
    assert_eq!(code(&reply), "agent_read_only");
    let reply = as_agent(
        app,
        &full,
        "POST",
        &format!("{base}/activity/12/cancel"),
        Some(json!({})),
    )
    .await;
    assert_eq!(code(&reply), "agent_read_only");
    let reply = as_agent(
        app,
        &full,
        "PUT",
        &format!("{base}/settings"),
        Some(json!({ "agent_access": "off" })),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::OK,
        "agents may lower access: {}",
        reply.body
    );

    client
        .ok(
            "PUT",
            &format!("{base}/settings"),
            Some(json!({ "agent_access": "read_write" })),
        )
        .await;
    let reply = as_agent(
        app,
        &full,
        "POST",
        &format!("{base}/execute"),
        Some(json!({ "sql": "DELETE FROM t WHERE id = 1" })),
    )
    .await;
    assert_eq!(code(&reply), "not_running");

    // A read-only grant reaches the read-only POST endpoints but not writes.
    let reader = client.agent("read-all").await;
    let reply = as_agent(
        app,
        &reader,
        "POST",
        &format!("{base}/query"),
        Some(json!({ "sql": "SELECT 1" })),
    )
    .await;
    assert_eq!(code(&reply), "not_running", "{}", reply.body);
    let reply = as_agent(
        app,
        &reader,
        "POST",
        &format!("{base}/explain"),
        Some(json!({ "sql": "SELECT 1" })),
    )
    .await;
    assert_eq!(code(&reply), "not_running", "{}", reply.body);
    let reply = as_agent(
        app,
        &reader,
        "POST",
        &format!("{base}/execute"),
        Some(json!({ "sql": "SELECT 1" })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_ne!(code(&reply), "not_running");

    let listed = send(
        app,
        "POST",
        "/mcp",
        Auth::Bearer(&reader),
        "application/json",
        Some(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
                .to_string()
                .into_bytes(),
        ),
    )
    .await;
    let tools = listed.body["result"]["tools"].as_array().unwrap();
    let tool = |name: &str| tools.iter().find(|t| t["name"] == name).cloned();
    let query_tool =
        tool("post_v1_services__id__db_query").expect("read grant lists the query tool");
    assert!(query_tool["description"]
        .as_str()
        .unwrap()
        .contains("databases:read"));
    let body = &query_tool["inputSchema"]["properties"]["body"];
    assert!(
        body["properties"]["sql"].is_object(),
        "body schema is inlined: {body}"
    );
    assert_eq!(
        query_tool["inputSchema"]["properties"]["query"]["properties"]["database"]["type"],
        "string"
    );
    assert!(tool("get_v1_services__id__db_databases").is_some());
    assert!(tool("post_v1_services__id__db_execute").is_none());
    let called = send(
        app,
        "POST",
        "/mcp",
        Auth::Bearer(&reader),
        "application/json",
        Some(
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "post_v1_services__id__db_query",
                "arguments": {"path": {"id": id}, "body": {"sql": "SELECT 1"}}
            }})
            .to_string()
            .into_bytes(),
        ),
    )
    .await;
    let text = called.body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.starts_with("HTTP 409") && text.contains("not_running"),
        "{}",
        called.body
    );
    assert!(tool("get_v1_services__id__db_insights").is_some());

    let audit: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action = 'database.console_settings'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audit.len(), 4);
}

async fn wait_ready(client: &Client, id: &str) -> Value {
    let mut last = Value::Null;
    for _ in 0..120 {
        let reply = client
            .call("GET", &format!("/api/v1/services/{id}/db/overview"), None)
            .await;
        if reply.status == StatusCode::OK {
            return reply.body;
        }
        last = reply.body;
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    panic!("database {id} never answered: {last}");
}

async fn create(
    client: &Client,
    environment_id: &str,
    server_id: &str,
    name: &str,
    engine: &str,
    version: &str,
) -> String {
    let created = client
        .ok(
            "POST",
            &format!("/api/v1/environments/{environment_id}/databases"),
            Some(json!({ "name": name, "engine": engine, "version": version, "server_id": server_id })),
        )
        .await;
    created["id"].as_str().unwrap().to_owned()
}

#[sqlx::test(migrations = "./migrations")]
async fn docker_console_round_trip(pool: PgPool) {
    if std::env::var("DYMINI_PANEL_DOCKER_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping: set DYMINI_PANEL_DOCKER_TESTS=1 to run Docker console tests");
        return;
    }
    let client = Client::owner(app(pool.clone())).await;
    let (server_id, environment_id) = client.environment("local").await;
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let pg = create(
        &client,
        &environment_id,
        &server_id,
        &format!("pg{suffix}"),
        "postgres",
        "16",
    )
    .await;
    let my = create(
        &client,
        &environment_id,
        &server_id,
        &format!("my{suffix}"),
        "mysql",
        "8.4",
    )
    .await;
    let rd = create(
        &client,
        &environment_id,
        &server_id,
        &format!("rd{suffix}"),
        "redis",
        "7.4",
    )
    .await;
    let maria = create(
        &client,
        &environment_id,
        &server_id,
        &format!("ma{suffix}"),
        "mariadb",
        "11.4",
    )
    .await;
    let result = std::panic::AssertUnwindSafe(round_trip(&client, &pg, &my, &rd, &maria));
    let outcome = futures_util::FutureExt::catch_unwind(result).await;
    for id in [&pg, &my, &rd, &maria] {
        client
            .call(
                "DELETE",
                &format!("/api/v1/services/{id}/database?purge_volume=true"),
                None,
            )
            .await;
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn postgres_database_selection(client: &Client, base: &str) {
    let database = "dbname=postgres";
    let selector = "database=dbname%3Dpostgres";
    client
        .ok(
            "POST",
            &format!("{base}/execute"),
            Some(json!({ "sql": "CREATE DATABASE \"dbname=postgres\"" })),
        )
        .await;
    client.ok(
        "POST",
        &format!("{base}/execute?{selector}"),
        Some(json!({ "sql": "CREATE TABLE selected_only (id int); INSERT INTO selected_only VALUES (42)" })),
    ).await;
    let list = client.ok("GET", &format!("{base}/databases"), None).await;
    assert_eq!(list["default_database"], "app");
    let databases = list["databases"].as_array().unwrap();
    assert!(databases
        .iter()
        .any(|db| db["name"] == database && db["size_bytes"].is_number()));
    assert!(databases.iter().all(|db| db["name"] != "template1"));

    let overview = client
        .ok("GET", &format!("{base}/overview?{selector}"), None)
        .await;
    assert_eq!(overview["chart_metrics"], json!([]));
    assert!(overview["stats"]
        .as_array()
        .unwrap()
        .iter()
        .any(|stat| { stat["key"] == "tables" && stat["value"].as_f64() == Some(1.0) }));
    let tables = client
        .ok("GET", &format!("{base}/tables?{selector}"), None)
        .await;
    assert_eq!(tables[0]["name"], "selected_only");
    assert_eq!(
        client.ok("GET", &format!("{base}/tables"), None).await,
        json!([])
    );
    let table = client
        .ok(
            "GET",
            &format!("{base}/table?name=selected_only&{selector}"),
            None,
        )
        .await;
    assert_eq!(table["columns"][0]["name"], "id");
    let rows = client
        .ok(
            "GET",
            &format!("{base}/rows?name=selected_only&{selector}"),
            None,
        )
        .await;
    assert_eq!(rows["result"]["rows"], json!([["42"]]));
    let query = client
        .ok(
            "POST",
            &format!("{base}/query?{selector}"),
            Some(json!({ "sql": "SELECT current_database(), id FROM selected_only" })),
        )
        .await;
    assert_eq!(query["result"]["rows"], json!([[database, "42"]]));
    client
        .ok(
            "POST",
            &format!("{base}/explain?{selector}"),
            Some(json!({ "sql": "SELECT * FROM selected_only" })),
        )
        .await;
    let insights = client
        .ok("GET", &format!("{base}/insights?{selector}"), None)
        .await;
    assert!(insights["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|finding| finding["object"] == r#""public"."selected_only""#));
    let missing = client
        .call(
            "POST",
            &format!("{base}/query?database=missing"),
            Some(json!({ "sql": "SELECT current_database()" })),
        )
        .await;
    assert_eq!(code(&missing), "query_failed");
}

async fn round_trip(client: &Client, pg: &str, my: &str, rd: &str, maria: &str) {
    // Postgres
    let overview = wait_ready(client, pg).await;
    assert!(
        overview["stats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["key"] == "connections"),
        "{overview}"
    );
    let base = format!("/api/v1/services/{pg}/db");
    postgres_database_selection(client, &base).await;
    let created = client
        .ok(
            "POST",
            &format!("{base}/execute"),
            Some(json!({ "sql": "CREATE TABLE notes (id int PRIMARY KEY, body text, note text);\nINSERT INTO notes VALUES (1, 'a,b', NULL), (2, '', 'multi\nline') RETURNING id;" })),
        )
        .await;
    assert_eq!(created["transactional"], true);
    assert_eq!(created["statements"][1]["affected_rows"], 2, "{created}");
    assert_eq!(
        created["statements"][1]["result"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let rows = client
        .ok(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT * FROM notes ORDER BY id" })),
        )
        .await;
    assert_eq!(rows["result"]["columns"], json!(["id", "body", "note"]));
    assert_eq!(
        rows["result"]["rows"],
        json!([["1", "a,b", null], ["2", "", "multi\nline"]])
    );
    let capped = client
        .ok(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT generate_series(1, 50) AS n", "max_rows": 10 })),
        )
        .await;
    assert_eq!(capped["result"]["rows"].as_array().unwrap().len(), 10);
    assert_eq!(capped["result"]["truncated"], true);
    let write = client
        .call(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "DELETE FROM notes" })),
        )
        .await;
    assert_eq!(code(&write), "write_statement");
    let sneaky = client.call("POST", &format!("{base}/query"), Some(json!({ "sql": "SELECT 1 FROM (SELECT set_config('default_transaction_read_only', 'off', false)) s" }))).await;
    assert_eq!(code(&sneaky), "read_denied");
    let shell = client
        .call(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "\\! id" })),
        )
        .await;
    assert_eq!(code(&shell), "invalid_sql");
    let drop = client
        .call(
            "POST",
            &format!("{base}/execute"),
            Some(json!({ "sql": "DROP TABLE notes" })),
        )
        .await;
    assert_eq!(drop.status, StatusCode::CONFLICT);
    assert_eq!(code(&drop), "confirmation_required");
    let failed = client.call("POST", &format!("{base}/execute"), Some(json!({ "sql": "INSERT INTO notes VALUES (3, 'x', 'y'); INSERT INTO missing VALUES (1)" }))).await;
    assert_eq!(code(&failed), "statement_failed");
    assert!(
        failed.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Statement 2 of 2 failed"),
        "{}",
        failed.body
    );
    assert!(failed.body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("rolled back"));
    let count = client
        .ok(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT count(*) AS n FROM notes" })),
        )
        .await;
    assert_eq!(
        count["result"]["rows"][0][0], "2",
        "failed script was rolled back"
    );
    let index = client
        .ok(
            "POST",
            &format!("{base}/execute"),
            Some(json!({ "sql": "CREATE INDEX CONCURRENTLY notes_body ON notes (body)" })),
        )
        .await;
    assert_eq!(index["transactional"], false);
    let tables = client.ok("GET", &format!("{base}/tables"), None).await;
    assert!(tables
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "notes"));
    let detail = client
        .ok("GET", &format!("{base}/table?name=notes"), None)
        .await;
    assert_eq!(detail["columns"].as_array().unwrap().len(), 3);
    assert!(detail["indexes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["name"] == "notes_body"));
    let missing = client
        .call("GET", &format!("{base}/table?name=nope"), None)
        .await;
    assert!(missing.status.is_client_error());
    let page = client
        .ok(
            "GET",
            &format!("{base}/rows?name=notes&limit=1&order_by=id&order=desc"),
            None,
        )
        .await;
    assert_eq!(page["result"]["rows"][0][0], "2");
    assert_eq!(page["result"]["truncated"], true);
    let plan = client
        .ok(
            "POST",
            &format!("{base}/explain"),
            Some(json!({ "sql": "SELECT * FROM notes WHERE id = 1", "analyze": true })),
        )
        .await;
    assert!(
        plan["result"]["rows"]
            .to_string()
            .contains("Execution Time"),
        "{plan}"
    );
    let insights = client.ok("GET", &format!("{base}/insights"), None).await;
    assert!(
        insights["skipped"].as_array().unwrap().is_empty(),
        "{insights}"
    );
    client.ok("GET", &format!("{base}/activity"), None).await;
    let dropped = client
        .ok(
            "POST",
            &format!("{base}/execute"),
            Some(json!({ "sql": "DROP TABLE notes", "confirm_destructive": true })),
        )
        .await;
    assert_eq!(dropped["statements"][0]["tag"], "DROP TABLE");

    // MySQL
    wait_ready(client, my).await;
    let base = format!("/api/v1/services/{my}/db");
    let created = client
        .ok(
            "POST",
            &format!("{base}/execute"),
            Some(json!({ "sql": "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT); INSERT INTO notes VALUES (1, 'a<b>&'), (2, NULL);" })),
        )
        .await;
    assert_eq!(created["transactional"], false);
    assert_eq!(created["statements"][1]["affected_rows"], 2, "{created}");
    let rows = client
        .ok(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT * FROM notes ORDER BY id" })),
        )
        .await;
    assert_eq!(rows["result"]["rows"], json!([["1", "a<b>&"], ["2", null]]));
    let atomic = client.call("POST", &format!("{base}/execute"), Some(json!({ "sql": "INSERT INTO notes VALUES (3, 'x'); INSERT INTO notes VALUES (1, 'dup')" }))).await;
    assert_eq!(code(&atomic), "statement_failed", "{}", atomic.body);
    let count = client
        .ok(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT COUNT(*) AS n FROM notes" })),
        )
        .await;
    assert_eq!(count["result"]["rows"][0][0], "2");
    let blocked = client
        .call(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "system id" })),
        )
        .await;
    assert_eq!(code(&blocked), "invalid_sql");
    let detail = client
        .ok("GET", &format!("{base}/table?name=notes"), None)
        .await;
    assert_eq!(detail["columns"].as_array().unwrap().len(), 2);
    client.ok("GET", &format!("{base}/insights"), None).await;
    client.ok("GET", &format!("{base}/activity"), None).await;
    client
        .ok(
            "POST",
            &format!("{base}/explain"),
            Some(json!({ "sql": "SELECT * FROM notes" })),
        )
        .await;

    // MariaDB: its own client binary and statement timeout setting.
    wait_ready(client, maria).await;
    let base = format!("/api/v1/services/{maria}/db");
    client
        .ok("POST", &format!("{base}/execute"), Some(json!({ "sql": "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)" })))
        .await;
    let rows = client
        .ok(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT id FROM t ORDER BY id", "timeout_secs": 5 })),
        )
        .await;
    assert_eq!(rows["result"]["rows"], json!([["1"], ["2"]]));
    let slow = client
        .call(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT SLEEP(5) AS s", "timeout_secs": 1 })),
        )
        .await;
    assert_eq!(code(&slow), "query_timeout", "{}", slow.body);
    client.ok("GET", &format!("{base}/insights"), None).await;

    // Redis
    wait_ready(client, rd).await;
    let base = format!("/api/v1/services/{rd}/db");
    client
        .ok(
            "POST",
            &format!("{base}/redis/execute"),
            Some(json!({ "args": ["HSET", "user:1", "name", "Ann", "age", "30"] })),
        )
        .await;
    client
        .ok(
            "POST",
            &format!("{base}/redis/execute"),
            Some(json!({ "command": "SET greeting \"hello world\" EX 600" })),
        )
        .await;
    let got = client
        .ok(
            "POST",
            &format!("{base}/redis/query"),
            Some(json!({ "args": ["HGETALL", "user:1"] })),
        )
        .await;
    assert_eq!(got["reply"]["name"], "Ann", "{got}");
    let write = client
        .call(
            "POST",
            &format!("{base}/redis/query"),
            Some(json!({ "args": ["DEL", "user:1"] })),
        )
        .await;
    assert_eq!(code(&write), "write_statement");
    let keys = client
        .call(
            "POST",
            &format!("{base}/redis/query"),
            Some(json!({ "args": ["KEYS", "*"] })),
        )
        .await;
    assert_eq!(code(&keys), "invalid_sql");
    let error = client
        .call(
            "POST",
            &format!("{base}/redis/query"),
            Some(json!({ "args": ["GET", "user:1"] })),
        )
        .await;
    assert_eq!(
        code(&error),
        "query_failed",
        "WRONGTYPE is reported: {}",
        error.body
    );
    let page = client
        .ok("GET", &format!("{base}/keys?pattern=*&count=100"), None)
        .await;
    assert_eq!(page["keys"].as_array().unwrap().len(), 2, "{page}");
    let key = client
        .ok("GET", &format!("{base}/key?key=user:1"), None)
        .await;
    assert_eq!(key["type"], "hash");
    assert_eq!(key["length"], 2);
    let ttl = client
        .ok("GET", &format!("{base}/key?key=greeting"), None)
        .await;
    assert_eq!(ttl["value"], "hello world");
    assert!(ttl["ttl_ms"].as_i64().unwrap() > 0);
    let flush = client
        .call(
            "POST",
            &format!("{base}/redis/execute"),
            Some(json!({ "args": ["FLUSHALL"] })),
        )
        .await;
    assert_eq!(code(&flush), "confirmation_required");
    let insights = client.ok("GET", &format!("{base}/insights"), None).await;
    assert!(
        insights["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == "no_maxmemory"),
        "{insights}"
    );
    let sessions = client.ok("GET", &format!("{base}/activity"), None).await;
    assert!(!sessions.as_array().unwrap().is_empty());
    let sql = client
        .call(
            "POST",
            &format!("{base}/query"),
            Some(json!({ "sql": "SELECT 1" })),
        )
        .await;
    assert_eq!(code(&sql), "engine_mismatch");
}

const COMPOSE_DATABASES: &str = r#"
services:
  database:
    image: postgres:16
    environment:
      POSTGRES_PASSWORD: ${DB_PASSWORD:-compose-test-password}
      POSTGRES_DB: console_app
      POSTGRES_USER: console_owner
    command: ["postgres", "-p", "5440"]
    volumes:
      - postgres-data:/var/lib/postgresql/data
  cache:
    image: redis:7.4
    environment:
      REDIS_PASSWORD: ${CACHE_PASSWORD:-compose-test-cache}
    command: ["sh", "-c", 'exec redis-server --port 6380 --requirepass "$$REDIS_PASSWORD"']
  worker:
    image: example.invalid/team/worker:latest
    profiles: ["worker"]
volumes:
  postgres-data:
"#;

async fn create_database_stack(client: &Client, kind: &str) -> String {
    create_stack_with_databases(client, kind, COMPOSE_DATABASES).await
}

async fn create_stack_with_databases(client: &Client, kind: &str, compose: &str) -> String {
    let (server, environment) = client.environment(kind).await;
    client
        .ok(
            "POST",
            &format!("/api/v1/environments/{environment}/stacks"),
            Some(json!({
                "name": "website", "server_id": server, "source": "inline",
                "compose_yaml": compose
            })),
        )
        .await["service"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[sqlx::test(migrations = "./migrations")]
async fn compose_database_registration_and_access(pool: PgPool) {
    let client = Client::owner(app(pool.clone())).await;
    let stack = create_database_stack(&client, "remote").await;
    let inventory = format!("/api/v1/services/{stack}/stack/components");
    let saved_path = format!("/api/v1/services/{stack}/stack/databases/database");
    let listed = client.ok("GET", &inventory, None).await;
    assert_eq!(listed[0]["name"], "cache");
    assert_eq!(listed[0]["suggested_engine"], "redis");
    assert_eq!(listed[1]["suggested_engine"], "postgres");
    assert_eq!(listed[1]["suggested_database"], "console_app");
    assert_eq!(listed[1]["suggested_username"], "console_owner");
    assert_eq!(listed[2]["suggested_engine"], Value::Null);
    assert_eq!(listed[1]["database"], Value::Null);
    let mut connection = json!({
        "engine": "postgres", "username": "console_owner", "database": "postgres",
        "port": 5440, "password": "compose-test-password"
    });
    let bad_login = client
        .call(
            "PUT",
            &saved_path,
            Some(json!({
                "engine": "postgres", "username": "console_owner", "database": "host=unrelated-db"
            })),
        )
        .await;
    assert_eq!(code(&bad_login), "invalid_login");
    let saved = client
        .ok("PUT", &saved_path, Some(connection.clone()))
        .await;
    assert!(saved.get("password").is_none());
    assert_eq!(saved["port"], 5440);
    let id = saved["id"].as_str().unwrap();
    let inventory_rows = client.ok("GET", "/api/v1/databases", None).await;
    assert_eq!(inventory_rows[0]["id"], id);
    assert_eq!(inventory_rows[0]["source"], "compose");
    assert_eq!(inventory_rows[0]["sampled_at"], Value::Null);
    assert!(inventory_rows[0].get("password").is_none());
    let db = format!("/api/v1/services/{id}/db");
    let settings = format!("{db}/settings");
    assert_eq!(
        client.ok("GET", &settings, None).await["agent_access"],
        "off"
    );
    let encrypted: Vec<u8> = sqlx::query_scalar("SELECT password_enc FROM compose_databases")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(encrypted, b"compose-test-password");
    let token = client.agent("full").await;
    let via_mcp = as_agent(
        &client.app,
        &token,
        "POST",
        &format!("{db}/query?database=console_app"),
        Some(json!({"sql": "SELECT 1"})),
    )
    .await;
    assert_eq!(code(&via_mcp), "agent_access_off");
    let list = as_agent(&client.app, &token, "GET", &format!("{db}/databases"), None).await;
    assert_eq!(code(&list), "agent_access_off");
    let elevate = as_agent(
        &client.app,
        &token,
        "PUT",
        &settings,
        Some(json!({"agent_access":"read"})),
    )
    .await;
    assert_eq!(code(&elevate), "agent_cannot_raise_access");
    let tools = as_agent(
        &client.app,
        &token,
        "POST",
        "/mcp",
        Some(json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params": {
                "name":"get_v1_services__id__stack_components",
                "arguments":{"path":{"id":stack}}
            }
        })),
    )
    .await;
    let result = tools.body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(result.contains(id), "{result}");
    assert!(!result.contains("compose-test-password"));
    let read_write = client
        .call(
            "PUT",
            &settings,
            Some(json!({"agent_access": "read_write"})),
        )
        .await;
    assert_eq!(code(&read_write), "compose_database_read_only");
    assert_eq!(
        client
            .ok(
                "PUT",
                &settings,
                Some(json!({"agent_access":"read","max_rows":123,"timeout_secs":7}))
            )
            .await["agent_access"],
        "read"
    );
    let configured = client.ok("GET", &settings, None).await;
    connection.as_object_mut().unwrap().remove("password");
    connection["database"] = json!("console_app");
    connection["username"] = json!("another_user");
    connection["port"] = json!(5432);
    let updated = client.ok("PUT", &saved_path, Some(connection)).await;
    assert_eq!(updated["id"], id);
    assert_eq!(updated["database"], "console_app");
    assert_eq!(updated["username"], "another_user");
    assert_eq!(updated["port"], 5432);
    let kept: Vec<u8> = sqlx::query_scalar("SELECT password_enc FROM compose_databases")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, encrypted);
    assert_eq!(client.ok("GET", &settings, None).await, configured);
    let engine_change = client
        .call("PUT", &saved_path, Some(json!({"engine":"redis"})))
        .await;
    assert_eq!(code(&engine_change), "database_identity_changed");

    let write = client
        .call(
            "POST",
            &format!("{db}/execute?database=console_app"),
            Some(json!({"sql": "SELECT 1"})),
        )
        .await;
    assert_eq!(code(&write), "compose_database_read_only");

    assert_eq!(
        client.call("DELETE", &saved_path, None).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        client.call("GET", &settings, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client.ok("GET", &inventory, None).await[1]["database"],
        Value::Null
    );
}

async fn compose_action(client: &Client, stack: &str, action: &str) {
    let started = client
        .ok(
            "POST",
            &format!("/api/v1/services/{stack}/stack/{action}"),
            None,
        )
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let deployments = client
            .ok(
                "GET",
                &format!("/api/v1/services/{stack}/deployments"),
                None,
            )
            .await;
        let deployment = deployments
            .as_array()
            .unwrap()
            .iter()
            .find(|deployment| deployment["id"] == started["id"])
            .unwrap();
        match deployment["status"].as_str() {
            Some("succeeded") => return,
            Some("running" | "queued") => (),
            _ => panic!("Compose {action} failed: {deployment}"),
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Compose {action} timed out"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn connect_using_environment(
    client: &Client,
    stack: &str,
    component: &str,
    request: Value,
) -> Value {
    let path = format!("/api/v1/services/{stack}/stack/databases/{component}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let response = client.call("PUT", &path, Some(request.clone())).await;
        if response.status.is_success() {
            assert!(response.body.get("password").is_none());
            return response.body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{component} did not accept container credentials: {}",
            response.body
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn compose_databases_run_read_only_and_survive_redeploy(pool: PgPool) {
    if std::env::var("DYMINI_PANEL_DOCKER_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping: set DYMINI_PANEL_DOCKER_TESTS=1 to run Docker console tests");
        return;
    }
    let state = state(pool);
    let client = Client::owner(dymini_panel_server::router(state.clone())).await;
    let stack = create_database_stack(&client, "local").await;
    let run = std::panic::AssertUnwindSafe(async {
        for (key, value) in [
            ("DB_PASSWORD", "postgres-password with spaces"),
            ("CACHE_PASSWORD", "redis-password with spaces"),
        ] {
            client
                .ok(
                    "PUT",
                    &format!("/api/v1/services/{stack}/env"),
                    Some(json!({"key":key,"value":value,"is_build_secret":false})),
                )
                .await;
        }
        compose_action(&client, &stack, "up").await;
        let pg = connect_using_environment(
            &client, &stack, "database",
            json!({"engine":"postgres","database":"postgres","port":5440,"use_runtime_credentials":true}),
        ).await;
        assert_eq!(pg["username"], "console_owner");
        let redis = connect_using_environment(
            &client,
            &stack,
            "cache",
            json!({"engine":"redis","port":6380,"use_runtime_credentials":true}),
        )
        .await;
        let pg = pg["id"].as_str().unwrap();
        let redis = redis["id"].as_str().unwrap();
        assert_eq!(wait_ready(&client, pg).await["engine"], "postgres");
        assert_eq!(wait_ready(&client, redis).await["engine"], "redis");
        dymini_panel_server::start_monitoring(&state);
        for (id, metric) in [(pg, "db_connections"), (redis, "db_memory_bytes")] {
            let path = format!("/api/v1/metrics?service_id={id}&metrics={metric}&range=15m");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let chart = client.ok("GET", &path, None).await;
                if !chart["series"][0]["points"].as_array().unwrap().is_empty() {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Missing history for {metric}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        let base = format!("/api/v1/services/{pg}/db");
        let list = client.ok("GET", &format!("{base}/databases"), None).await;
        assert_eq!(list["default_database"], "postgres");
        assert!(list["databases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|db| db["name"] == "console_app"));
        client
            .ok(
                "PUT",
                &format!("{base}/settings"),
                Some(json!({"agent_access":"read"})),
            )
            .await;
        let token = client.agent("full").await;
        let reply = as_agent(
            &client.app,
            &token,
            "POST",
            "/mcp",
            Some(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": "post_v1_services__id__db_query",
                    "arguments": {
                        "path": {"id":pg},
                        "query": {"database":"console_app"},
                        "body": {"sql":"SELECT current_database()"}
                    }
                }
            })),
        )
        .await;
        let result = reply.body["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            result.starts_with("HTTP 200") && result.contains("console_app"),
            "{result}"
        );
        let result = client
            .ok(
                "POST",
                &format!("{base}/query"),
                Some(json!({
                    "sql": "SELECT current_database(), 42 AS answer"
                })),
            )
            .await;
        assert_eq!(result["result"]["rows"], json!([["postgres", "42"]]));
        let tables = client.ok("GET", &format!("{base}/tables"), None).await;
        assert!(tables.is_array());
        let edited = client
            .ok(
                "PUT",
                &format!("/api/v1/services/{stack}/stack/databases/database"),
                Some(json!({
                    "engine": "postgres", "database": "console_app", "username": "console_owner",
                    "port": 5440
                })),
            )
            .await;
        assert_eq!(edited["id"], pg);
        let result = client
            .ok(
                "POST",
                &format!("{base}/query"),
                Some(json!({"sql":"SELECT current_database()"})),
            )
            .await;
        assert_eq!(result["result"]["rows"], json!([["console_app"]]));

        let redis_base = format!("/api/v1/services/{redis}/db");
        let keys = client.ok("GET", &format!("{redis_base}/keys"), None).await;
        assert_eq!(keys["keys"], json!([]));
        let write = client
            .call(
                "POST",
                &format!("{redis_base}/redis/execute"),
                Some(json!({
                    "command": "SET foo bar"
                })),
            )
            .await;
        assert_eq!(code(&write), "compose_database_read_only");

        compose_action(&client, &stack, "down").await;
        let stopped = client.call("GET", &format!("{base}/overview"), None).await;
        assert_eq!(code(&stopped), "not_running");
        compose_action(&client, &stack, "up").await;
        assert_eq!(wait_ready(&client, pg).await["engine"], "postgres");
        assert_eq!(wait_ready(&client, redis).await["engine"], "redis");
    });
    let outcome = futures_util::FutureExt::catch_unwind(run).await;
    let cleanup = client
        .call(
            "DELETE",
            &format!("/api/v1/services/{stack}/stack?volumes=true"),
            None,
        )
        .await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
    assert!(cleanup.status.is_success(), "{}", cleanup.body);
}

const EXTRACTION_STACK: &str = r#"
services:
  app:
    image: redis:7.4
    command: ["sleep", "infinity"]
    depends_on: [database, cache]
    environment:
      REDISCLI_AUTH: ${CACHE_PASSWORD:-isolated-redis-password}
  database:
    image: postgres:16
    environment:
      POSTGRES_PASSWORD: isolated-postgres-password
      POSTGRES_DB: app
      POSTGRES_USER: app
    command: ["postgres", "-p", "5440"]
    volumes:
      - db-data:/var/lib/postgresql/data
  cache:
    image: redis:7.4
    command: ["redis-server", "--port", "6380", "--appendonly", "yes", "--requirepass", "${CACHE_PASSWORD:-isolated-redis-password}"]
    volumes:
      - cache-data:/data
volumes:
  db-data:
  cache-data:
"#;

#[sqlx::test(migrations = "./migrations")]
async fn compose_database_extraction_preserves_live_data_and_stack_networks(pool: PgPool) {
    if std::env::var("DYMINI_PANEL_DOCKER_TESTS").as_deref() != Ok("1") {
        return;
    }
    let state = state(pool);
    let client = Client::owner(dymini_panel_server::router(state.clone())).await;
    let stack = create_stack_with_databases(&client, "local", EXTRACTION_STACK).await;
    let stack_path = format!("/api/v1/services/{stack}/stack");
    client
        .ok(
            "PUT",
            &format!("/api/v1/services/{stack}/env"),
            Some(json!({"key":"COMPOSE_REMOVE_ORPHANS","value":"true","is_build_secret":false})),
        )
        .await;
    compose_action(&client, &stack, "up").await;
    let spec = client.ok("GET", &stack_path, None).await;
    let project = spec["project"].as_str().unwrap();
    let app_container = format!("{project}-app-1");
    let run = std::panic::AssertUnwindSafe(async {
        let pg = connect_using_environment(
            &client,
            &stack,
            "database",
            json!({"engine":"postgres","port":5440,"use_runtime_credentials":true}),
        )
        .await;
        let redis = connect_using_environment(
            &client,
            &stack,
            "cache",
            json!({"engine":"redis","port":6380,"use_runtime_credentials":true}),
        )
        .await;
        let cache_seed = state
            .local_driver
            .exec(
                &app_container,
                [
                    "redis-cli",
                    "-h",
                    "cache",
                    "-p",
                    "6380",
                    "SET",
                    "migration-check",
                    "retained",
                ]
                .map(str::to_owned)
                .into(),
            )
            .await
            .unwrap();
        assert_eq!(cache_seed.output.trim(), "OK");
        let full = client.agent("full").await;
        let mut plans = Vec::new();
        for (component, connected) in [("database", &pg), ("cache", &redis)] {
            let route = format!("{stack_path}/databases/{component}/extraction");
            let plan = client.ok("GET", &route, None).await;
            assert_eq!(plan["database_id"], connected["id"]);
            assert_eq!(plan["storage_kind"], "volume");
            assert!(plan["network_names"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == &format!("{project}_default")));
            let current = plan["container_id"].as_str().unwrap();
            let database = connected["id"].as_str().unwrap();
            assert!(state.local_driver.container_running(current).await.unwrap());
            let stale = client.call("POST", &route,
                Some(json!({"name": format!("standalone-{component}"), "expected_container_id": "stale"}))).await;
            assert_eq!(code(&stale), "database_container_changed");
            let request = json!({"name": format!("standalone-{component}"), "expected_container_id": current});
            let extracted =
                if component == "cache" {
                    let result = as_agent(
                    &client.app, &full, "POST", "/mcp", Some(json!({
                        "jsonrpc":"2.0", "id":1, "method":"tools/call",
                        "params":{
                            "name":"post_v1_services__id__stack_databases__component__extraction",
                            "arguments":{"path":{"id":stack,"component":component},"body":request}
                        }
                    })),
                ).await;
                    let content = result.body["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap();
                    assert!(
                        content.starts_with("HTTP 200") && content.contains(database),
                        "{content}"
                    );
                    client
                        .ok("GET", &format!("/api/v1/services/{database}"), None)
                        .await
                } else {
                    client.ok("POST", &route, Some(request.clone())).await
                };
            assert_eq!(extracted["id"], connected["id"]);
            let recorded: String =
                sqlx::query_scalar("SELECT current_container_id FROM services WHERE id = $1")
                    .bind(uuid::Uuid::parse_str(database).unwrap())
                    .fetch_one(&state.pool)
                    .await
                    .unwrap();
            assert_eq!(recorded, current);
            assert_eq!(extracted["kind"], "database");
            let retried = client.ok("POST", &route, Some(request)).await;
            assert_eq!(retried["id"], extracted["id"]);
            let settings = client
                .ok(
                    "GET",
                    &format!("/api/v1/services/{database}/db/settings"),
                    None,
                )
                .await;
            assert_eq!(settings["agent_access"], "off");
            plans.push(plan);
        }
        let pg_id = pg["id"].as_str().unwrap();
        let redis_id = redis["id"].as_str().unwrap();
        let inventory = client.ok("GET", "/api/v1/databases", None).await;
        assert_eq!(inventory.as_array().unwrap().len(), 2);
        assert!(inventory
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["source"] == "extracted"));
        let source = client.ok("GET", &stack_path, None).await;
        assert_eq!(source["services"].as_array().unwrap().len(), 1);
        assert!(!source["compose_yaml"]
            .as_str()
            .unwrap()
            .contains("depends_on:"));
        compose_action(&client, &stack, "up").await;
        let after_deploy = state
            .local_driver
            .exec(
                &app_container,
                [
                    "redis-cli",
                    "-h",
                    "cache",
                    "-p",
                    "6380",
                    "GET",
                    "migration-check",
                ]
                .map(str::to_owned)
                .into(),
            )
            .await
            .unwrap();
        assert_eq!(after_deploy.output.trim(), "retained");
        let ready = client
            .ok(
                "GET",
                &format!("/api/v1/services/{pg_id}/db/overview"),
                None,
            )
            .await;
        assert_eq!(ready["engine"], "postgres");
        client.ok("POST", &format!("/api/v1/services/{pg_id}/db/execute"),
            Some(json!({"sql":"CREATE TABLE extraction_check (value text); INSERT INTO extraction_check VALUES ('retained')"}))).await;
        client
            .ok("DELETE", &format!("{stack_path}?volumes=true"), None)
            .await;
        for plan in &plans {
            assert!(state
                .local_driver
                .container_running(plan["container_id"].as_str().unwrap())
                .await
                .unwrap());
        }
        let pg_data = client
            .ok(
                "POST",
                &format!("/api/v1/services/{pg_id}/db/query"),
                Some(json!({"sql":"SELECT value FROM extraction_check"})),
            )
            .await;
        assert_eq!(pg_data["result"]["rows"], json!([["retained"]]));
        let redis_data = client
            .ok(
                "POST",
                &format!("/api/v1/services/{redis_id}/db/redis/query"),
                Some(json!({"command":"GET migration-check"})),
            )
            .await;
        assert_eq!(redis_data["reply"], "retained");
        for id in [pg_id, redis_id] {
            client
                .ok("DELETE", &format!("/api/v1/services/{id}/database"), None)
                .await;
        }
    });
    let outcome = futures_util::FutureExt::catch_unwind(run).await;
    // Compose resources are intentionally left by a successful extraction.
    // Clean up only this test's randomly named resources.
    for component in ["app", "cache", "database"] {
        let _ = state
            .local_driver
            .remove_container(&format!("{project}-{component}-1"), true)
            .await;
    }
    for volume in ["db-data", "cache-data"] {
        let _ = state
            .local_driver
            .remove_volume(&format!("{project}_{volume}"))
            .await;
    }
    let _ = tokio::process::Command::new("docker")
        .args(["network", "rm", &format!("{project}_default")])
        .output()
        .await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

const OTHER_DATABASE_ENGINES: &str = r#"
services:
  app:
    image: redis:7.4
    command: ["sleep", "infinity"]
  mysql:
    image: mysql:8.4
    command: ["mysqld", "--port=4406"]
    environment:
      MYSQL_DATABASE: app
      MYSQL_USER: app
      MYSQL_PASSWORD: isolated-mysql-app-password
      MYSQL_ROOT_PASSWORD: isolated-mysql-root-password
    volumes:
      - mysql-data:/var/lib/mysql
  mariadb:
    image: mariadb:11.4
    command: ["mariadbd", "--port=4407"]
    environment:
      MARIADB_DATABASE: app
      MARIADB_USER: app
      MARIADB_PASSWORD: isolated-mariadb-app-password
      MARIADB_ROOT_PASSWORD: isolated-mariadb-root-password
    volumes:
      - mariadb-data:/var/lib/mysql
  mongo:
    image: mongo:8
    command: ["mongod", "--port", "47017"]
    environment:
      MONGO_INITDB_DATABASE: app
      MONGO_INITDB_ROOT_USERNAME: admin
      MONGO_INITDB_ROOT_PASSWORD: isolated-mongo-root-password
    volumes:
      - mongo-data:/data/db
volumes:
  mysql-data:
  mariadb-data:
  mongo-data:
"#;

#[sqlx::test(migrations = "./migrations")]
async fn compose_database_extraction_for_mysql_mariadb_and_mongo(pool: PgPool) {
    if std::env::var("DYMINI_PANEL_DOCKER_TESTS").as_deref() != Ok("1") {
        return;
    }
    let state = state(pool);
    let client = Client::owner(dymini_panel_server::router(state.clone())).await;
    let stack = create_stack_with_databases(&client, "local", OTHER_DATABASE_ENGINES).await;
    let stack_path = format!("/api/v1/services/{stack}/stack");
    compose_action(&client, &stack, "up").await;
    let spec = client.ok("GET", &stack_path, None).await;
    let project = spec["project"].as_str().unwrap();
    let run = std::panic::AssertUnwindSafe(async {
        for (engine, port) in [("mysql", 4406), ("mariadb", 4407), ("mongo", 47017)] {
            let saved = connect_using_environment(
                &client,
                &stack,
                engine,
                json!({"engine":engine,"port":port,"use_runtime_credentials":true}),
            )
            .await;
            let id = saved["id"].as_str().unwrap();
            assert_eq!(saved["database"], "app");
            assert_eq!(
                saved["username"],
                if engine == "mongo" { "admin" } else { "app" }
            );
            let before = wait_ready(&client, id).await;
            assert_eq!(before["engine"], engine);
            assert!(
                before["stats"]
                    .as_array()
                    .is_some_and(|stats| !stats.is_empty()),
                "{before}"
            );
            let route = format!("{stack_path}/databases/{engine}/extraction");
            let plan = client.ok("GET", &route, None).await;
            let container = plan["container_id"].as_str().unwrap();
            let extracted = client
                .ok(
                    "POST",
                    &route,
                    Some(json!({
                        "expected_container_id": container, "name": format!("managed-{engine}")
                    })),
                )
                .await;
            assert_eq!(extracted["id"], saved["id"]);
            assert_eq!(extracted["spec"]["port"], port);
            assert!(state
                .local_driver
                .container_running(container)
                .await
                .unwrap());
            let overview = client
                .ok("GET", &format!("/api/v1/services/{id}/db/overview"), None)
                .await;
            assert_eq!(overview["server_version"], before["server_version"]);
            if engine != "mongo" {
                let response = client
                    .ok(
                        "POST",
                        &format!("/api/v1/services/{id}/db/query"),
                        Some(json!({"sql":"SELECT DATABASE() AS database_name"})),
                    )
                    .await;
                assert_eq!(response["result"]["rows"], json!([["app"]]));
            }
        }
        client
            .ok("DELETE", &format!("{stack_path}?volumes=true"), None)
            .await;
        let rows = client.ok("GET", "/api/v1/databases", None).await;
        assert_eq!(rows.as_array().unwrap().len(), 3);
        for row in rows.as_array().unwrap() {
            let id = row["id"].as_str().unwrap();
            assert_eq!(row["source"], "extracted");
            let ready = client
                .ok("GET", &format!("/api/v1/services/{id}/db/overview"), None)
                .await;
            assert_eq!(ready["engine"], row["engine"]);
            client
                .ok("DELETE", &format!("/api/v1/services/{id}/database"), None)
                .await;
        }
    });
    let outcome = futures_util::FutureExt::catch_unwind(run).await;
    for component in ["app", "mysql", "mariadb", "mongo"] {
        let _ = state
            .local_driver
            .remove_container(&format!("{project}-{component}-1"), true)
            .await;
    }
    for volume in ["mysql-data", "mariadb-data", "mongo-data"] {
        let _ = state
            .local_driver
            .remove_volume(&format!("{project}_{volume}"))
            .await;
    }
    let _ = tokio::process::Command::new("docker")
        .args(["network", "rm", &format!("{project}_default")])
        .output()
        .await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}
