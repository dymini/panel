use sqlx::PgPool;
use uuid::Uuid;

#[sqlx::test(migrations = "./migrations")]
async fn hosts_and_pages_enforce_separate_namespaces(pool: PgPool) {
    let shared: Uuid = sqlx::query_scalar(
        "INSERT INTO static_page_hosts (host, mode) VALUES ('pages.example.com', 'shared') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let dedicated: Uuid = sqlx::query_scalar(
        "INSERT INTO static_page_hosts (host, mode) VALUES ('site.example.com', 'dedicated') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for (host, mode, slug) in [(shared, "shared", "hello"), (dedicated, "dedicated", "")] {
        sqlx::query("INSERT INTO static_pages (host_id, mode, slug, name, html) VALUES ($1, $2, $3, 'Page', '<h1>Hello</h1>')")
            .bind(host).bind(mode).bind(slug).execute(&pool).await.unwrap();
    }
    for (host, mode, slug) in [
        (shared, "shared", "hello"),
        (shared, "shared", "../escape"),
        (shared, "dedicated", ""),
        (dedicated, "dedicated", "another"),
        (dedicated, "dedicated", ""),
    ] {
        assert!(sqlx::query("INSERT INTO static_pages (host_id, mode, slug, name, html) VALUES ($1, $2, $3, 'Page', '')")
            .bind(host).bind(mode).bind(slug).execute(&pool).await.is_err(), "unexpectedly accepted {mode}/{slug}");
    }
    assert!(sqlx::query(
        "INSERT INTO static_page_hosts (host, mode) VALUES ('other.example.com', 'shared')"
    )
    .execute(&pool)
    .await
    .is_err());
    assert!(sqlx::query(
        "UPDATE panel_settings SET panel_domain='PAGES.example.com' WHERE id=TRUE"
    )
    .execute(&pool)
    .await
    .is_err());
    assert!(sqlx::query(
        "UPDATE access_settings SET portal_host='pages.example.com' WHERE id=TRUE"
    )
    .execute(&pool)
    .await
    .is_err());
    sqlx::query("DELETE FROM static_page_hosts WHERE id = $1")
        .bind(shared)
        .execute(&pool)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM static_pages WHERE host_id = $1")
        .bind(shared)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn public_requests_are_isolated_by_hostname_and_slug(pool: PgPool) {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use tower::ServiceExt;

    let vars = HashMap::from([
        (
            "DATABASE_URL".into(),
            std::env::var("DATABASE_URL").unwrap(),
        ),
        ("DYMINI_PANEL_MASTER_KEY".into(), "cc".repeat(32)),
        ("DYMINI_PANEL_COOKIE_SECURE".into(), "false".into()),
        (
            "DYMINI_PANEL_PUBLIC_URL".into(),
            "https://panel.example".into(),
        ),
    ]);
    let app = dymini_panel_server::static_page_router(dymini_panel_server::AppState::new(
        pool.clone(),
        dymini_panel_server::Config::from_map(&vars, |_| unreachable!()).unwrap(),
    ));
    let shared: Uuid = sqlx::query_scalar("INSERT INTO static_page_hosts (host,mode) VALUES ('pages.example.com','shared') RETURNING id").fetch_one(&pool).await.unwrap();
    let dedicated: Uuid = sqlx::query_scalar("INSERT INTO static_page_hosts (host,mode) VALUES ('site.example.com','dedicated') RETURNING id").fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO static_pages (host_id,mode,slug,name,html) VALUES ($1,'shared','first','First','<h1>First</h1>'),($1,'shared','second','Second','<h1>Second</h1>'),($2,'dedicated','','Site','<h1>Site</h1>')")
        .bind(shared).bind(dedicated).execute(&pool).await.unwrap();
    for (host, path, expected) in [
        ("pages.example.com", "/first", "<h1>First</h1>"),
        ("pages.example.com", "/second/", "<h1>Second</h1>"),
        ("site.example.com", "/", "<h1>Site</h1>"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            expected
        );
    }
    for (host, path) in [
        ("pages.example.com", "/"),
        ("pages.example.com", "/first/other"),
        ("site.example.com", "/api/v1/system"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/")
                .header("host", "site.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let response = app
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/first")
                .header("host", "pages.example.com:443")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn authenticated_api_manages_pages_and_prevents_hostname_conflicts(pool: PgPool) {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use tower::ServiceExt;
    let vars = HashMap::from([
        (
            "DATABASE_URL".into(),
            std::env::var("DATABASE_URL").unwrap(),
        ),
        ("DYMINI_PANEL_MASTER_KEY".into(), "cc".repeat(32)),
        ("DYMINI_PANEL_SETUP_TOKEN".into(), "test-setup-token".into()),
        ("DYMINI_PANEL_COOKIE_SECURE".into(), "false".into()),
        (
            "DYMINI_PANEL_PUBLIC_URL".into(),
            "https://panel.example".into(),
        ),
    ]);
    let app = dymini_panel_server::router(dymini_panel_server::AppState::new(
        pool.clone(),
        dymini_panel_server::Config::from_map(&vars, |_| unreachable!()).unwrap(),
    ));
    let setup = app.clone().oneshot(Request::builder().method("POST").uri("/api/v1/setup").header("content-type", "application/json").body(Body::from(json!({"setup_token":"test-setup-token","email":"owner@example.com","password":"correct-horse-battery","display_name":"Owner"}).to_string())).unwrap()).await.unwrap();
    assert_eq!(setup.status(), StatusCode::OK);
    let cookie = setup.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let data: Value =
        serde_json::from_slice(&setup.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let csrf = data["csrf_token"].as_str().unwrap();
    async fn call(
        app: &axum::Router,
        method: &str,
        path: &str,
        cookie: &str,
        csrf: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("cookie", cookie)
                    .header("x-csrf-token", csrf)
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    let host_body = json!({"host":"PAGES.example.com","mode":"shared","routing_mode":"direct","ssl_mode":"none"});
    let (status, host) = call(
        &app,
        "POST",
        "/api/v1/static-page-hosts",
        &cookie,
        csrf,
        host_body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(host["host"], "pages.example.com");
    let host_id = host["id"].as_str().unwrap();
    let (status, _) = call(&app, "POST", "/api/v1/static-page-hosts", &cookie, csrf, json!({"host":"other.example.com","mode":"shared","routing_mode":"direct","ssl_mode":"none"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let page_body = json!({"host_id":host_id,"slug":"hello","name":"Hello","html":"<h1>Hi</h1>"});
    let (status, page) = call(
        &app,
        "POST",
        "/api/v1/static-pages",
        &cookie,
        csrf,
        page_body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = call(
        &app,
        "POST",
        "/api/v1/static-pages",
        &cookie,
        csrf,
        page_body,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        &app,
        "POST",
        "/api/v1/static-pages",
        &cookie,
        csrf,
        json!({"host_id":host_id,"slug":"../bad","name":"Bad","html":""}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &app,
        "PATCH",
        "/api/v1/panel",
        &cookie,
        csrf,
        json!({"panel_domain":"pages.example.com"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = call(
        &app,
        "DELETE",
        &format!("/api/v1/static-pages/{}", page["id"].as_str().unwrap()),
        &cookie,
        csrf,
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}
