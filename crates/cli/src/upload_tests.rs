use super::*;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fs, sync::Mutex};

#[test]
fn decimal_chunk_limits_and_inclusive_content_ranges() {
    for invalid in ["0", "-1", "96", "100", "1.5", "invalid"] {
        assert!(upload::chunk_bytes(invalid).is_err());
    }
    assert_eq!(upload::chunk_bytes("95").unwrap(), 95_000_000);
    let chunk = upload::chunk_bytes("1").unwrap();
    assert_eq!(upload::chunk_range(0, 2_000_001, chunk), "0-999999");
    assert_eq!(
        upload::chunk_range(chunk, 2_000_000, chunk),
        "1000000-1999999"
    );
    assert_eq!(
        upload::chunk_range(2 * chunk, 2_000_001, chunk),
        "2000000-2000000"
    );
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Scenario {
    #[default]
    Normal,
    Interrupted,
    Unavailable,
    Corrupt,
}

#[derive(Default)]
struct Registry {
    service: String,
    received: usize,
    hash: Sha256,
    patches: Vec<usize>,
    probes: usize,
    finished: bool,
    single: bool,
    scenario: Scenario,
}

const START: &str = "/v2/svc/blobs/uploads/";
const SESSION: &str = "/v2/svc/blobs/uploads/abc";
const IMAGES: &str = "/api/v1/services/svc/images";

async fn registry(
    State(state): State<Arc<Mutex<Registry>>>,
    method: Method,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer rdr_test");
    let mut reg = state.lock().unwrap();
    let n = body.len();
    if n > 0 {
        assert_eq!(headers["content-length"], n.to_string());
    }
    match (method, uri.path()) {
        (Method::GET, "/api/v1/services") => Json(json!([{
            "id":"svc","name":reg.service,"kind":"app","status":"running",
            "project_name":"project","environment_name":"test"
        }]))
        .into_response(),
        (Method::GET, IMAGES) => Json(json!([])).into_response(),
        (Method::POST, IMAGES) => {
            assert_eq!(query["tag"], "latest");
            assert_eq!(hex::encode(Sha256::digest(&body)), query["expected_sha256"]);
            reg.single = true;
            Json(json!({})).into_response()
        }
        (Method::POST, START) => {
            assert_eq!(query["tag"], "latest");
            assert_eq!(query["image_ref"], "test:latest");
            assert_eq!(n, 0);
            (
                StatusCode::ACCEPTED,
                [("location", format!("{SESSION}?at=0"))],
            )
                .into_response()
        }
        (method, SESSION) => {
            let start = reg.received;
            if method != Method::GET {
                assert_eq!(query["at"], start.to_string());
            }
            let status = match method {
                Method::PATCH => {
                    assert_eq!(
                        headers["content-range"],
                        format!("{start}-{}", start + n - 1)
                    );
                    reg.patches.push(n);
                    if reg.scenario == Scenario::Unavailable {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if reg.scenario == Scenario::Interrupted && reg.patches.len() == 1 {
                        // Origin committed a prefix before a gateway failure.
                        reg.hash.update(&body[..1234]);
                        reg.received += 1234;
                        return StatusCode::BAD_GATEWAY.into_response();
                    }
                    reg.hash.update(&body);
                    reg.received += n;
                    StatusCode::ACCEPTED
                }
                Method::GET => {
                    reg.probes += 1;
                    if reg.scenario == Scenario::Unavailable {
                        return StatusCode::METHOD_NOT_ALLOWED.into_response();
                    }
                    StatusCode::NO_CONTENT
                }
                Method::PUT => {
                    assert_eq!(n, 0);
                    assert_eq!(
                        query["digest"],
                        format!("sha256:{}", hex::encode(reg.hash.clone().finalize()))
                    );
                    reg.finished = true;
                    return (StatusCode::CREATED, Json(json!({}))).into_response();
                }
                _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
            };
            (
                status,
                [
                    ("location", format!("{SESSION}?at={}", reg.received)),
                    ("range", format!("0-{}", reg.received - 1)),
                ],
            )
                .into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn push_fixture(mb: usize, scenario: Scenario) -> (Registry, anyhow::Result<()>) {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctx = Context {
        config_path: dir.path().join("config.json"),
        url: Some(format!("http://{}", listener.local_addr().unwrap())),
        token: Some("rdr_test".into()),
        read_token: Box::new(|| Ok(String::new())),
        poll: Duration::from_millis(10),
    };
    // Isolate the fixture even when DYMINI_PANEL_IMAGE_DIR points to a real image store.
    let root = config::images_dir(&ctx.config_path);
    fs::create_dir_all(&root).unwrap();
    let fixture = tempfile::tempdir_in(root).unwrap();
    let images = fixture.path();
    let service = images.file_name().unwrap().to_str().unwrap();
    let mut file = fs::File::create(images.join("archive")).unwrap();
    let mut hash = Sha256::new();
    for i in 0..mb {
        let block = vec![i as u8; 1_000_000];
        hash.update(&block);
        file.write_all(&block).unwrap();
    }
    drop(file);
    if scenario == Scenario::Corrupt {
        hash.update(b"wrong");
    }
    let index = json!({"images":[{
        "tag":"latest", "service":service, "image_ref":"test:latest",
        "archive_file":"archive","compression":"zstd","size_bytes":mb*1_000_000,
        "sha256":hex::encode(hash.finalize()),"created_at":"2026-01-01T00:00:00Z"
    }]});
    fs::write(images.join("index.json"), index.to_string()).unwrap();

    let state = Arc::new(Mutex::new(Registry {
        service: service.to_owned(),
        scenario,
        ..Default::default()
    }));
    // The fake reverse proxy rejects oversized bodies with 413 before the registry sees them.
    let app = Router::new()
        .fallback(registry)
        .layer(DefaultBodyLimit::max(100_000_000))
        .with_state(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut args = vec!["push".into(), "--service".into(), service.into()];
    if scenario != Scenario::Normal {
        args.extend(["--chunk-size-mb".into(), "1".into()]);
    }
    let mut out = Vec::new();
    let result = run(args, &ctx, &mut out).await;
    server.abort();
    if result.is_ok() && mb == 213 {
        let progress = String::from_utf8(out).unwrap();
        for i in 1..=5 {
            assert!(progress.contains(&format!("chunk {i}/5")));
        }
    }
    let reg = std::mem::take(&mut *state.lock().unwrap());
    (reg, result)
}

#[tokio::test]
async fn pushes_213_mb_through_100_mb_proxy_using_rotating_locations() {
    let (reg, result) = push_fixture(213, Scenario::Normal).await;
    result.unwrap();
    assert_eq!(
        reg.patches,
        [50_000_000, 50_000_000, 50_000_000, 50_000_000, 13_000_000]
    );
    assert_eq!(reg.received, 213_000_000);
    assert!(reg.finished && !reg.single);
}

#[tokio::test]
async fn small_push_still_uses_one_post() {
    let (reg, result) = push_fixture(1, Scenario::Normal).await;
    result.unwrap();
    assert!(reg.single && reg.patches.is_empty() && !reg.finished);
}

#[tokio::test]
async fn resumes_at_first_uncommitted_byte_after_gateway_error() {
    let (reg, result) = push_fixture(3, Scenario::Interrupted).await;
    result.unwrap();
    assert_eq!(reg.probes, 1);
    assert_eq!(reg.received, 3_000_000);
    assert!(reg.finished && reg.patches.iter().all(|&n| n <= 1_000_000));
}

#[tokio::test]
async fn digest_mismatch_never_finalizes() {
    let (reg, result) = push_fixture(2, Scenario::Corrupt).await;
    assert!(format!("{:#}", result.unwrap_err()).contains("SHA-256 mismatch"));
    assert!(!reg.finished && !reg.single);
}

#[tokio::test]
async fn retries_three_times_without_status_support_then_identifies_blob_and_chunk() {
    let (reg, result) = push_fixture(2, Scenario::Unavailable).await;
    let message = format!("{:#}", result.unwrap_err());
    assert!(
        message.contains("test:latest") && message.contains("chunk 1/2"),
        "{message}"
    );
    assert_eq!(reg.patches, [1_000_000; 4]);
    assert!(!reg.finished);
}
