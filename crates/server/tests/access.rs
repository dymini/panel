//! Dymini Panel Access sign-in, the edge gate, and owner protection around it.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use dymini_panel_core::Cipher;
use dymini_panel_server::AppState;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tower::ServiceExt;

fn config(database_url: &str, siteverify: &str) -> dymini_panel_server::Config {
    let vars = HashMap::from([
        ("DATABASE_URL".into(), database_url.to_owned()),
        ("DYMINI_PANEL_MASTER_KEY".into(), "bb".repeat(32)),
        ("DYMINI_PANEL_SETUP_TOKEN".into(), "test-setup-token".into()),
        ("DYMINI_PANEL_COOKIE_SECURE".into(), "false".into()),
        ("DYMINI_PANEL_LOG_FORMAT".into(), "pretty".into()),
        (
            "DYMINI_PANEL_DATA_DIR".into(),
            std::env::temp_dir()
                .join(format!("dymini-panel-access-{}", uuid::Uuid::new_v4()))
                .display()
                .to_string(),
        ),
        (
            "DYMINI_PANEL_PUBLIC_URL".into(),
            "https://panel.example.com".into(),
        ),
        (
            "DYMINI_PANEL_TURNSTILE_SITEVERIFY_URL".into(),
            siteverify.to_owned(),
        ),
    ]);
    dymini_panel_server::Config::from_map(&vars, |_| unreachable!("no key file")).unwrap()
}

struct Reply {
    status: StatusCode,
    body: Value,
    cookie: Option<String>,
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    csrf: Option<&str>,
    body: Option<Value>,
) -> Reply {
    call_host(app, method, path, None, cookie, csrf, body).await
}

async fn call_host(
    app: &axum::Router,
    method: &str,
    path: &str,
    host: Option<&str>,
    cookie: Option<&str>,
    csrf: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(host) = host {
        builder = builder.header("host", host);
    }
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    if let Some(csrf) = csrf {
        builder = builder.header("x-csrf-token", csrf);
    }
    let request = if let Some(body) = body {
        builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::to_owned);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Reply {
        status,
        body,
        cookie: set_cookie,
    }
}

async fn turnstile() -> String {
    let app = axum::Router::new().route(
        "/siteverify",
        axum::routing::post(|| async {
            axum::Json(json!({
                "success": true,
                "action": "access_login",
                "hostname": "access.example.com"
            }))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}/siteverify")
}

#[sqlx::test(migrations = "./migrations")]
async fn access_blocks_unknown_people_and_limits_a_host(pool: PgPool) {
    let siteverify = turnstile().await;
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://dymini-panel:dymini-panel@127.0.0.1:5432/dymini-panel".into()
    });
    let app = dymini_panel_server::router(AppState::new(pool.clone(), config(&url, &siteverify)));

    let setup = call(
        &app,
        "POST",
        "/api/v1/setup",
        None,
        None,
        Some(json!({
            "setup_token": "test-setup-token",
            "email": "owner@example.com",
            "password": "correct-horse-battery"
        })),
    )
    .await;
    assert_eq!(setup.status, StatusCode::OK);
    let panel_cookie = setup.cookie.unwrap();
    let csrf = setup.body["csrf_token"].as_str().unwrap();

    let settings = call(
        &app,
        "PUT",
        "/api/v1/access/settings",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({
            "turnstile_site_key": "0xSITE",
            "turnstile_secret": "secret-value",
            "turnstile_hostnames": ["access.example.com"],
            "email_provider": "none"
        })),
    )
    .await;
    assert_eq!(settings.status, StatusCode::OK, "{}", settings.body);
    assert!(settings.body["has_turnstile_secret"].as_bool().unwrap());
    assert_eq!(
        settings.body["google_redirect_uri"],
        "https://panel.example.com/api/v1/access/login/google/callback"
    );
    let missing = gate(&app, "00", "").await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    let _ = gate_secret(&pool).await;

    let created = call(
        &app,
        "POST",
        "/api/v1/access/identities",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "email": "accountant@example.com", "display_name": "Ada", "admin": true })),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    assert!(created.body["owner"].as_bool().unwrap());

    let blocked = call(
        &app,
        "POST",
        "/api/v1/access/login/email",
        None,
        None,
        Some(json!({
            "email": "stranger@example.com",
            "turnstile_token": "token"
        })),
    )
    .await;
    assert_eq!(blocked.status, StatusCode::FORBIDDEN);
    assert_eq!(blocked.body["error"]["code"], "access_blocked");

    sqlx::query(
        "INSERT INTO access_codes (email, code_hash, purpose, expires_at)
         VALUES ($1, encode(digest($2, 'sha256'), 'hex'), 'login', now() + interval '10 minutes')",
    )
    .bind("accountant@example.com")
    .bind("123456")
    .execute(&pool)
    .await
    .unwrap();

    let verified = call(
        &app,
        "POST",
        "/api/v1/access/login/email/verify",
        None,
        None,
        Some(json!({
            "email": "accountant@example.com",
            "code": "123456",
            "turnstile_token": "token"
        })),
    )
    .await;
    assert_eq!(verified.status, StatusCode::OK, "{}", verified.body);
    let access_cookie = verified.cookie.unwrap();
    assert!(access_cookie.starts_with("dymini_panel_access="));

    let me = call(
        &app,
        "GET",
        "/api/v1/access/me",
        Some(&access_cookie),
        None,
        None,
    )
    .await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(me.body["email"], "accountant@example.com");
    assert!(me.body["admin"].as_bool().unwrap());

    let server = call(
        &app,
        "POST",
        "/api/v1/servers",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "name": "local", "kind": "local" })),
    )
    .await;
    let project = call(
        &app,
        "POST",
        "/api/v1/projects",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "name": "finance" })),
    )
    .await;
    let environment = call(
        &app,
        "POST",
        &format!(
            "/api/v1/projects/{}/environments",
            project.body["id"].as_str().unwrap()
        ),
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "name": "prod" })),
    )
    .await;
    let service = call(
        &app,
        "POST",
        &format!("/api/v1/environments/{}/services", environment.body["id"].as_str().unwrap()),
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({
            "name": "invoices",
            "kind": "application",
            "server_id": server.body["id"],
            "spec": { "image": "ghcr.io/acme/invoices:1", "ports": [{ "container": 80, "host": 80 }] }
        })),
    )
    .await;
    let service_id = service.body["id"].as_str().unwrap();
    let network = call(
        &app,
        "PATCH",
        &format!("/api/v1/services/{service_id}/network"),
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "isolation": true })),
    )
    .await;
    assert_eq!(network.status, StatusCode::OK, "{}", network.body);

    let policy = call(
        &app,
        "PUT",
        &format!("/api/v1/access/services/{service_id}"),
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({
            "enabled": true,
            "bypass_paths": ["/v1/blobs"],
            "rules": [{ "kind": "email", "email": "accountant@example.com" }]
        })),
    )
    .await;
    assert_eq!(policy.status, StatusCode::OK, "{}", policy.body);
    let domain: uuid::Uuid = sqlx::query_scalar("INSERT INTO domains(service_id,host,target_port,ssl_mode) VALUES($1,'invoices.example.com',80,'none') RETURNING id")
        .bind(uuid::Uuid::parse_str(service_id).unwrap()).fetch_one(&pool).await.unwrap();
    let path_app =
        dymini_panel_server::router(AppState::new(pool.clone(), config(&url, &siteverify)));
    let secret = gate_secret(&pool).await;
    for path in ["/v1/blobs", "/v1/blobs/abc?download=1"] {
        assert_eq!(
            gate_path(&path_app, &secret, "", path).await,
            StatusCode::OK
        );
    }
    for path in [
        "/",
        "/dashboard",
        "/v1/blobs-extra",
        "/v1/blobs/%2e%2e/admin",
    ] {
        assert_ne!(
            gate_path(&path_app, &secret, "", path).await,
            StatusCode::OK,
            "{path}"
        );
    }
    let invalid = call(
        &app,
        "PUT",
        &format!("/api/v1/access/services/{service_id}"),
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({"enabled":true,"bypass_paths":["/"],"rules":[]})),
    )
    .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    let preserved = call(
        &app,
        "GET",
        &format!("/api/v1/access/services/{service_id}"),
        Some(&panel_cookie),
        None,
        None,
    )
    .await;
    assert_eq!(preserved.body["bypass_paths"], json!(["/v1/blobs"]));
    sqlx::query("DELETE FROM domains WHERE id=$1")
        .bind(domain)
        .execute(&pool)
        .await
        .unwrap();

    let apps = call(
        &app,
        "GET",
        "/api/v1/access/apps",
        Some(&access_cookie),
        None,
        None,
    )
    .await;
    assert_eq!(apps.status, StatusCode::OK, "{}", apps.body);
    assert_eq!(apps.body[0]["name"], "invoices");

    let rule = call(
        &app,
        "POST",
        "/api/v1/security/rate-limits",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({
            "name": "invoices",
            "host": "invoices.example.com",
            "limit_count": 1,
            "window_secs": 60,
            "key_kind": "ip"
        })),
    )
    .await;
    assert_eq!(rule.status, StatusCode::CREATED, "{}", rule.body);

    let secret = gate_secret(&pool).await;
    assert_eq!(secret.len(), 64);
    let first = gate(&app, &secret, &access_cookie).await;
    assert_eq!(first, StatusCode::OK);
    let second = gate(&app, &secret, &access_cookie).await;
    assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);

    sqlx::query(
        "INSERT INTO access_codes (email, code_hash, purpose, return_host, return_path, expires_at)
         VALUES ($1, encode(digest($2, 'sha256'), 'hex'), 'handoff', $3, '/', now() + interval '2 minutes')",
    )
    .bind("accountant@example.com")
    .bind("handoff-code")
    .bind("invoices.example.com")
    .execute(&pool)
    .await
    .unwrap();
    let callback = "/api/v1/access/callback?code=handoff-code";
    sqlx::query("INSERT INTO domains(service_id,host,target_port,ssl_mode) VALUES($1,'invoices.example.com',80,'none')")
        .bind(uuid::Uuid::parse_str(service_id).unwrap()).execute(&pool).await.unwrap();
    let replies = futures_util::future::join_all((0..8).map(|_| {
        call_host(
            &app,
            "GET",
            callback,
            Some("invoices.example.com"),
            None,
            None,
            None,
        )
    }))
    .await;
    let redeemed = replies
        .iter()
        .filter(|reply| reply.status == StatusCode::TEMPORARY_REDIRECT && reply.cookie.is_some())
        .count();
    assert_eq!(redeemed, 1, "a handoff code must redeem exactly once");
    let again = call_host(
        &app,
        "GET",
        callback,
        Some("invoices.example.com"),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(again.status, StatusCode::FORBIDDEN);
    assert!(again.cookie.is_none());
}

async fn gate(app: &axum::Router, secret: &str, cookie: &str) -> StatusCode {
    gate_path(app, secret, cookie, "/").await
}

async fn gate_path(app: &axum::Router, secret: &str, cookie: &str, path: &str) -> StatusCode {
    let request = Request::builder()
        .uri(format!("/api/v1/edge/gate?k={secret}"))
        .header("x-forwarded-host", "invoices.example.com")
        .header("x-forwarded-uri", path)
        .header("x-forwarded-method", "GET")
        .header("x-forwarded-for", "203.0.113.8")
        .header("cookie", cookie)
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

async fn gate_secret(pool: &PgPool) -> String {
    let bytes: Vec<u8> = sqlx::query_scalar("SELECT gate_secret_enc FROM access_settings WHERE id")
        .fetch_one(pool)
        .await
        .unwrap();
    let cipher = Cipher::new([0xbb; 32]);
    String::from_utf8(cipher.decrypt(&bytes).unwrap()).unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn portal_lists_all_authorized_services_and_domains(pool: PgPool) {
    let siteverify = turnstile().await;
    let url = std::env::var("DATABASE_URL").unwrap();
    let app = dymini_panel_server::router(AppState::new(pool.clone(), config(&url, &siteverify)));
    let server: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO servers(name,kind) VALUES('local','local') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let project: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO projects(name) VALUES('access-apps') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let environment: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO environments(project_id,name) VALUES($1,'prod') RETURNING id",
    )
    .bind(project)
    .fetch_one(&pool)
    .await
    .unwrap();
    let identity: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO access_identities(email) VALUES('person@example.com') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let parent: uuid::Uuid = sqlx::query_scalar("INSERT INTO access_departments(name,slug) VALUES('Engineering','engineering') RETURNING id").fetch_one(&pool).await.unwrap();
    let child: uuid::Uuid = sqlx::query_scalar("INSERT INTO access_departments(name,slug,parent_id) VALUES('Platform','platform',$1) RETURNING id").bind(parent).fetch_one(&pool).await.unwrap();
    let rank: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO access_ranks(name,slug,level) VALUES('Lead','lead',40) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO access_memberships(identity_id,department_id,rank_id) VALUES($1,$2,$3)",
    )
    .bind(identity)
    .bind(child)
    .bind(rank)
    .execute(&pool)
    .await
    .unwrap();
    for (name, kind, enabled) in [
        ("email", "email", true),
        ("department", "department", true),
        ("rank", "rank", true),
        ("plugin", "email", true),
        ("stopped", "email", true),
        ("preview", "email", true),
        ("denied", "email", true),
        ("disabled", "email", false),
    ] {
        let service: uuid::Uuid = sqlx::query_scalar("INSERT INTO services(environment_id,server_id,name,kind,status) VALUES($1,$2,$3,$4,$5) RETURNING id")
            .bind(environment).bind(server).bind(name).bind(if name=="plugin" {"compose"}else{"application"}).bind(if name=="stopped" {"stopped"}else{"running"}).fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO access_policies(service_id,enabled) VALUES($1,$2)")
            .bind(service)
            .bind(enabled)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO access_rules(service_id,kind,email,department_id,rank_id) VALUES($1,$2,$3,$4,$5)")
            .bind(service).bind(kind).bind((kind=="email").then_some(if name=="denied" {"other@example.com"}else{"person@example.com"}))
            .bind((kind=="department").then_some(parent)).bind((kind=="rank").then_some(rank)).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO domains(service_id,host,target_port,is_preview,ssl_mode) VALUES($1,$2,8080,$3,'none')",
        )
        .bind(service)
        .bind(format!("{name}.example.com"))
        .bind(name == "preview")
        .execute(&pool)
        .await
        .unwrap();
        if name == "email" {
            sqlx::query("INSERT INTO domains(service_id,host,target_port,path_prefix,ssl_mode) VALUES($1,'alias.example.com',8080,'/','none'),($1,'alias.example.com',8080,'/admin','none')").bind(service).execute(&pool).await.unwrap();
        }
        if name == "plugin" {
            sqlx::query("INSERT INTO plugin_installs(plugin,service_id,installed_version,image) VALUES('dockside',$1,'0.2.2','dockside:test')").bind(service).execute(&pool).await.unwrap();
        }
    }
    sqlx::query("WITH added AS (INSERT INTO services(environment_id,server_id,name,kind) SELECT $1,$2,'extra-'||n,'application' FROM generate_series(1,25) n RETURNING id) INSERT INTO access_policies(service_id,enabled) SELECT id,TRUE FROM added")
        .bind(environment).bind(server).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO access_rules(service_id,kind,email) SELECT id,'email','person@example.com' FROM services WHERE name LIKE 'extra-%'").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO access_sessions(identity_id,token_hash,csrf_token,host,expires_at) VALUES($1,encode(digest('portal-token','sha256'),'hex'),'csrf','',now()+interval '1 hour')").bind(identity).execute(&pool).await.unwrap();
    let cookie = "dymini_panel_access=portal-token";
    let listed = call(&app, "GET", "/api/v1/access/apps", Some(cookie), None, None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let rows = listed.body.as_array().unwrap();
    assert_eq!(rows.len(), 31, "{}", listed.body);
    for name in [
        "email",
        "department",
        "rank",
        "plugin",
        "stopped",
        "preview",
    ] {
        assert!(rows.iter().any(|r| r["name"] == name), "{name}");
    }
    for name in ["denied", "disabled"] {
        assert!(!rows.iter().any(|r| r["name"] == name), "{name}");
    }
    let email = rows.iter().find(|r| r["name"] == "email").unwrap();
    assert_eq!(email["host"], "email.example.com");
    assert_eq!(
        email["hosts"],
        json!(["email.example.com", "alias.example.com"])
    );
    let preview = rows.iter().find(|r| r["name"] == "preview").unwrap();
    assert_eq!(preview["hosts"], json!(["preview.example.com"]));
    assert_eq!(
        rows.iter().find(|r| r["name"] == "extra-1").unwrap()["hosts"],
        json!([])
    );
    sqlx::query("DELETE FROM access_rules")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&app, "GET", "/api/v1/access/apps", Some(cookie), None, None)
            .await
            .body,
        json!([])
    );
    sqlx::query("UPDATE access_identities SET status='blocked' WHERE id=$1")
        .bind(identity)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        call(&app, "GET", "/api/v1/access/apps", Some(cookie), None, None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&app, "GET", "/api/v1/access/apps", None, None, None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

/// A blocked administrator loses an open session at once: no admin routes, no
/// unblocking themselves, and apps that introspect the session refuse it.
#[sqlx::test(migrations = "./migrations")]
async fn blocking_a_person_ends_their_open_sessions(pool: PgPool) {
    let url = std::env::var("DATABASE_URL").unwrap();
    let app = dymini_panel_server::router(AppState::new(
        pool.clone(),
        config(&url, "http://127.0.0.1:9/siteverify"),
    ));
    let setup = call(
        &app,
        "POST",
        "/api/v1/setup",
        None,
        None,
        Some(json!({
            "setup_token": "test-setup-token",
            "email": "owner@example.com",
            "password": "correct-horse-battery"
        })),
    )
    .await;
    let panel_cookie = setup.cookie.unwrap();
    let csrf = setup.body["csrf_token"].as_str().unwrap();
    let created = call(
        &app,
        "POST",
        "/api/v1/access/identities",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "email": "ada@example.com", "admin": true })),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let id = created.body["id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/access/identities/{id}");
    let person: uuid::Uuid = id.parse().unwrap();
    let service: uuid::Uuid = sqlx::query_scalar(
        "WITH p AS (INSERT INTO projects(name) VALUES('p') RETURNING id),
              e AS (INSERT INTO environments(project_id,name) SELECT id,'prod' FROM p RETURNING id),
              s AS (INSERT INTO servers(name,kind) VALUES('s','local') RETURNING id),
              v AS (INSERT INTO services(environment_id,server_id,name,kind,spec) SELECT e.id,s.id,'app','application','{}' FROM e,s RETURNING id),
              d AS (INSERT INTO domains(service_id,host,target_port,ssl_mode) SELECT id,'app.example.com',80,'none' FROM v),
              a AS (INSERT INTO access_policies(service_id,enabled) SELECT id,TRUE FROM v),
              r AS (INSERT INTO access_rules(service_id,kind,email) SELECT id,'email','ada@example.com' FROM v),
              t AS (INSERT INTO access_service_tokens(service_id,token_hash,token_enc) SELECT id,encode(digest('rdr_acc_test','sha256'),'hex'),'x' FROM v)
         SELECT id FROM v",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!service.is_nil());
    let open_sessions = || async {
        sqlx::query(
            "INSERT INTO access_sessions(identity_id,token_hash,csrf_token,host,expires_at)
             VALUES($1,encode(digest('portal','sha256'),'hex'),'c','',now()+interval '1 hour'),
                   ($1,encode(digest('app','sha256'),'hex'),'c','app.example.com',now()+interval '1 hour')",
        )
        .bind(person)
        .execute(&pool)
        .await
        .unwrap();
    };
    let introspect = || async {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/access/introspect")
            .header("authorization", "Bearer rdr_acc_test")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "session": "app" }).to_string()))
            .unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    };
    let portal = Some("dymini_panel_access=portal");
    let list = "/api/v1/access/identities";
    open_sessions().await;
    assert_eq!(introspect().await, StatusCode::OK);
    assert_eq!(
        call(&app, "GET", list, portal, None, None).await.status,
        StatusCode::OK
    );

    // Blocked while the session row is still there.
    sqlx::query("UPDATE access_identities SET status='blocked' WHERE id=$1")
        .bind(person)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(introspect().await, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&app, "GET", list, portal, None, None).await.status,
        StatusCode::FORBIDDEN
    );
    let active = json!({ "email": "ada@example.com", "status": "active" });
    let own = call(
        &app,
        "PATCH",
        &path,
        portal,
        Some("c"),
        Some(active.clone()),
    )
    .await;
    assert_eq!(own.status, StatusCode::FORBIDDEN, "{}", own.body);

    // Blocking through the API drops the sessions, so unblocking does not revive them.
    for status in ["blocked", "active"] {
        let saved = call(
            &app,
            "PATCH",
            &path,
            Some(&panel_cookie),
            Some(csrf),
            Some(json!({ "email": "ada@example.com", "status": status })),
        )
        .await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    }
    assert_eq!(introspect().await, StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "./migrations")]
async fn shared_cloudflare_portal_warns_without_opening_admin_routes(pool: PgPool) {
    let siteverify = turnstile().await;
    let url = std::env::var("DATABASE_URL").unwrap();
    let app = dymini_panel_server::router(AppState::new(pool.clone(), config(&url, &siteverify)));
    let owner=call(&app,"POST","/api/v1/setup",None,None,Some(json!({"setup_token":"test-setup-token","email":"owner@example.com","password":"correct-horse-battery"}))).await;
    assert_eq!(owner.status, StatusCode::OK, "{}", owner.body);
    let cookie = owner.cookie.unwrap();
    sqlx::query("UPDATE panel_settings SET panel_domain='panel.example.com' WHERE id=TRUE")
        .execute(&pool)
        .await
        .unwrap();
    let settings = call(
        &app,
        "GET",
        "/api/v1/access/settings",
        Some(&cookie),
        None,
        None,
    )
    .await;
    assert_eq!(settings.body["warnings"], json!([]));
    sqlx::query("UPDATE cloudflare_settings SET access_enforced=TRUE,team_domain='myteam.cloudflareaccess.com',access_aud='test-audience' WHERE id=TRUE").execute(&pool).await.unwrap();
    for portal in [None, Some("panel.example.com"), Some("access.example.com")] {
        sqlx::query("UPDATE access_settings SET portal_host=$1 WHERE id=TRUE")
            .bind(portal)
            .execute(&pool)
            .await
            .unwrap();
        let settings = call(
            &app,
            "GET",
            "/api/v1/access/settings",
            Some(&cookie),
            None,
            None,
        )
        .await;
        assert_eq!(settings.status, StatusCode::OK, "{}", settings.body);
        let conflict = portal != Some("access.example.com");
        assert_eq!(
            !settings.body["warnings"].as_array().unwrap().is_empty(),
            conflict
        );
        let readiness = call(
            &app,
            "GET",
            "/api/v1/cloudflare/preflight",
            Some(&cookie),
            None,
            None,
        )
        .await;
        assert_eq!(readiness.status, StatusCode::OK, "{}", readiness.body);
        let diagnostic = readiness.body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "dymini_panel_access_portal_cloudflare");
        assert_eq!(diagnostic.is_some(), conflict);
        if let Some(diagnostic) = diagnostic {
            assert_eq!(diagnostic["ok"], false);
            assert_eq!(diagnostic["required"], true);
            assert!(diagnostic["message"]
                .as_str()
                .unwrap()
                .contains("dedicated portal hostname"));
        }
    }
    for path in [
        "/access",
        "/api/v1/access/settings",
        "/api/v1/access/login/google",
        "/assets/app.js",
        "/api/v1/me",
    ] {
        let blocked = call_host(
            &app,
            "GET",
            path,
            Some("panel.example.com"),
            Some(&cookie),
            None,
            None,
        )
        .await;
        assert_eq!(blocked.status, StatusCode::FORBIDDEN, "{path}");
    }
}

#[sqlx::test(migrations = "./migrations")]
async fn parallel_code_guesses_share_five_attempts(pool: PgPool) {
    let siteverify = turnstile().await;
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://dymini-panel:dymini-panel@127.0.0.1:5432/dymini-panel".into()
    });
    let app = dymini_panel_server::router(AppState::new(pool.clone(), config(&url, &siteverify)));
    let setup = call(
        &app,
        "POST",
        "/api/v1/setup",
        None,
        None,
        Some(json!({ "setup_token": "test-setup-token", "email": "owner@example.com", "password": "correct-horse-battery" })),
    )
    .await;
    let panel_cookie = setup.cookie.unwrap();
    let csrf = setup.body["csrf_token"].as_str().unwrap();
    let settings = call(
        &app,
        "PUT",
        "/api/v1/access/settings",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({
            "turnstile_site_key": "0xSITE",
            "turnstile_secret": "secret-value",
            "turnstile_hostnames": ["access.example.com"],
            "email_provider": "none"
        })),
    )
    .await;
    assert_eq!(settings.status, StatusCode::OK, "{}", settings.body);
    let created = call(
        &app,
        "POST",
        "/api/v1/access/identities",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "email": "ada@example.com", "display_name": "Ada" })),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    sqlx::query(
        "INSERT INTO access_codes (email, code_hash, purpose, expires_at)
         VALUES ($1, encode(digest($2, 'sha256'), 'hex'), 'login', now() + interval '10 minutes')",
    )
    .bind("ada@example.com")
    .bind("123456")
    .execute(&pool)
    .await
    .unwrap();

    // Each guess comes through the local proxy with its own client address,
    // so the per-IP limit does not stop any of them.
    let verify = |code: &'static str, client: usize| {
        let app = app.clone();
        async move {
            let mut request = Request::builder()
                .method("POST")
                .uri("/api/v1/access/login/email/verify")
                .header("content-type", "application/json")
                .header("x-forwarded-for", format!("203.0.113.{client}"))
                .body(Body::from(
                    json!({
                        "email": "ada@example.com",
                        "code": code,
                        "turnstile_token": "token"
                    })
                    .to_string(),
                ))
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 40000)),
            ));
            app.oneshot(request).await.unwrap().status()
        }
    };
    let guesses = (1..=20).map(|client| tokio::spawn(verify("000000", client)));
    for guess in guesses {
        let status = guess.await.unwrap();
        assert_ne!(status, StatusCode::OK);
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
    }
    let (attempts, used): (i32, bool) = sqlx::query_as(
        "SELECT attempts, used_at IS NOT NULL FROM access_codes WHERE email = 'ada@example.com'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, 5);
    assert!(used);
    assert_ne!(verify("123456", 99).await, StatusCode::OK);
}

async fn google_mock() -> String {
    let app = axum::Router::new()
        .route(
            "/token",
            axum::routing::post(|| async { axum::Json(json!({ "access_token": "google-token" })) }),
        )
        .route(
            "/userinfo",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "sub": "google-sub-1",
                    "email": "accountant@example.com",
                    "email_verified": true
                }))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}")
}

async fn google_callback(
    app: &axum::Router,
    query: &str,
    cookie: Option<&str>,
) -> (StatusCode, Vec<String>) {
    let mut builder = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/access/login/google/callback?{query}"));
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let cookies = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect();
    (response.status(), cookies)
}

#[sqlx::test(migrations = "./migrations")]
async fn google_callback_requires_the_browser_that_started_sign_in(pool: PgPool) {
    let siteverify = turnstile().await;
    let google = google_mock().await;
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
        "postgres://dymini-panel:dymini-panel@127.0.0.1:5432/dymini-panel".into()
    });
    let mut config = config(&url, &siteverify);
    config.google_token_url = format!("{google}/token");
    config.google_userinfo_url = format!("{google}/userinfo");
    let app = dymini_panel_server::router(AppState::new(pool.clone(), config));

    let setup = call(
        &app,
        "POST",
        "/api/v1/setup",
        None,
        None,
        Some(json!({
            "setup_token": "test-setup-token",
            "email": "owner@example.com",
            "password": "correct-horse-battery"
        })),
    )
    .await;
    let panel_cookie = setup.cookie.unwrap();
    let csrf = setup.body["csrf_token"].as_str().unwrap();
    let settings = call(
        &app,
        "PUT",
        "/api/v1/access/settings",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({
            "turnstile_site_key": "0xSITE",
            "turnstile_secret": "secret-value",
            "turnstile_hostnames": ["access.example.com"],
            "google_client_id": "client-id",
            "google_client_secret": "client-secret",
            "email_provider": "none"
        })),
    )
    .await;
    assert_eq!(settings.status, StatusCode::OK, "{}", settings.body);
    let created = call(
        &app,
        "POST",
        "/api/v1/access/identities",
        Some(&panel_cookie),
        Some(csrf),
        Some(json!({ "email": "accountant@example.com", "display_name": "Ada" })),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

    let start = call(
        &app,
        "POST",
        "/api/v1/access/login/google",
        None,
        None,
        Some(json!({ "turnstile_token": "token" })),
    )
    .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let state_cookie = start.cookie.unwrap();
    assert!(state_cookie.starts_with("dymini_panel_access_google="));
    let google_url = start.body["url"].as_str().unwrap();
    let state = google_url
        .split('&')
        .find_map(|part| part.strip_prefix("state="))
        .unwrap();
    let query = format!("code=attacker-code&state={state}");

    let (status, cookies) = google_callback(&app, &query, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!cookies
        .iter()
        .any(|c| c.starts_with("dymini_panel_access=")));

    let (status, cookies) = google_callback(
        &app,
        &query,
        Some("dymini_panel_access_google=0123456789abcdef"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!cookies
        .iter()
        .any(|c| c.starts_with("dymini_panel_access=")));

    let (status, cookies) = google_callback(&app, &query, Some(&state_cookie)).await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert!(cookies
        .iter()
        .any(|c| c.starts_with("dymini_panel_access=")));
    assert!(cookies
        .iter()
        .any(|c| c.starts_with("dymini_panel_access_google=;") && c.contains("Max-Age=0")));
}
