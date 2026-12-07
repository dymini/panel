use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use bytes::Bytes;
use dymini_panel_core::{EdgeConfig, ProxyRoute, TlsMode};
use http_body_util::{BodyExt, Empty, Full};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

use super::*;

fn document(port: u16) -> EdgeConfig {
    EdgeConfig {
        routes: vec![ProxyRoute {
            name: "site".into(),
            host: "app.example.com".into(),
            path_prefix: "/".into(),
            container: "localhost".into(),
            port,
            https_redirect: false,
            tls: TlsMode::None,
            basic_auth_user: None,
            basic_auth_hash: None,
            gate: false,
            access_handoff: false,
            access_required: None,
            access_bypass_paths: vec![],
        }],
        certificates: vec![],
        gate: None,
        tunnel_hosts: vec![],
        rate_limits: vec![],
    }
}

#[tokio::test]
async fn serves_streams_over_h2_tls_and_sanitizes_forwarding_headers() {
    serve_test(false).await;
}

#[tokio::test]
async fn serves_an_existing_traefik_certificate_on_cutover() {
    serve_test(true).await;
}

async fn serve_test(legacy: bool) {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = document(backend.local_addr().unwrap().port());
    config.routes[0].tls = if legacy {
        TlsMode::LetsEncrypt
    } else {
        TlsMode::Custom
    };
    config.routes[0].https_redirect = true;
    let cert = rcgen::generate_simple_self_signed(vec!["app.example.com".into()]).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let paths = ["site.crt", "site.key"];
    use base64::Engine;
    for (name, label, der) in [
        (paths[0], "CERTIFICATE", cert.cert.der().to_vec()),
        (paths[1], "PRIVATE KEY", cert.signing_key.serialize_der()),
    ] {
        let base64 = base64::engine::general_purpose::STANDARD.encode(der);
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(directory.path().join(name))
            .unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .unwrap();
        writeln!(
            file,
            "-----BEGIN {label}-----\n{base64}\n-----END {label}-----"
        )
        .unwrap();
    }
    let legacy_acme = if legacy {
        let encode = |name| {
            base64::engine::general_purpose::STANDARD
                .encode(std::fs::read(directory.path().join(name)).unwrap())
        };
        let document = serde_json::json!({
            "letsencrypt": {"Certificates": [{"certificate": encode(paths[0]), "key": encode(paths[1])}]}
        });
        let path = directory.path().join("acme.json");
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        Some(path)
    } else {
        config.certificates.push(dymini_panel_core::TlsMaterial {
            cert_file: "/etc/dymini-panel/traefik/certs/site.crt".into(),
            key_file: "/etc/dymini-panel/traefik/certs/site.key".into(),
        });
        None
    };

    let backend_task = tokio::spawn(async move {
        let (stream, _) = backend.accept().await.unwrap();
        hyper::server::conn::http1::Builder::new()
            .serve_connection(
                TokioIo::new(stream),
                service_fn(
                    |request: hyper::Request<hyper::body::Incoming>| async move {
                        assert_eq!(request.headers()["x-forwarded-proto"], "https");
                        assert_eq!(request.headers()["x-forwarded-for"], "127.0.0.1");
                        assert!(!request
                            .headers()
                            .contains_key("x-dymini-panel-access-email"));
                        assert!(!request.headers().contains_key("cf-connecting-ip"));
                        Ok::<_, Infallible>(hyper::Response::new(request.into_body()))
                    },
                ),
            )
            .await
            .unwrap();
    });
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let metrics = Arc::new(EdgeMetrics::new());
    let sources = CertificateSources::new(
        directory.path().into(),
        legacy_acme,
        None,
        provider.clone(),
        metrics.clone(),
    )
    .unwrap();
    let bytes = serde_json::to_vec(&config).unwrap();
    let snapshot = Snapshot::load(&bytes, &sources).unwrap();
    assert!(snapshot.missing_tls.is_empty());
    assert_eq!(snapshot.acme_hosts.contains_key("app.example.com"), legacy);
    let proxy = Arc::new(Proxy::new(
        snapshot,
        AccessLogger::disabled(),
        metrics,
        false,
    ));
    let cleartext = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let https = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cleartext_address = cleartext.local_addr().unwrap();
    let https_address = https.local_addr().unwrap();
    let (drain, receiver) = watch::channel(false);
    let slots = Arc::new(Semaphore::new(8));
    let http_task = tokio::spawn(accept(
        cleartext,
        false,
        proxy.worker(),
        slots.clone(),
        receiver.clone(),
    ));
    let tls_task = tokio::spawn(accept(https, true, proxy.worker(), slots, receiver));

    let client =
        Client::builder(TokioExecutor::new()).build::<_, Empty<Bytes>>(HttpConnector::new());
    let redirect = client
        .request(
            hyper::Request::get(format!("http://{cleartext_address}/some/path?q=1"))
                .header("Host", "app.example.com")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(redirect.status(), 308);
    assert_eq!(
        redirect.headers()["location"],
        "https://app.example.com/some/path?q=1"
    );
    drop(client);

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let tcp = TcpStream::connect(https_address).await.unwrap();
    let tls = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("app.example.com").unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    let (mut client, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    let connection_task = tokio::spawn(connection);
    let response = client
        .send_request(
            hyper::Request::post("https://app.example.com/upload")
                .header("x-forwarded-for", "192.0.2.10")
                .header("cf-connecting-ip", "192.0.2.10")
                .header("x-dymini-panel-access-email", "spoofed@example.com")
                .body(Full::new(Bytes::from(vec![b'a'; 512 * 1024])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.as_ref(), vec![b'a'; 512 * 1024].as_slice());
    drop(client);
    drain.send(true).unwrap();
    http_task.await.unwrap().unwrap();
    tls_task.await.unwrap().unwrap();
    connection_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn websocket_upgrades_keep_a_connection_slot_and_relay_frames() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = document(backend.local_addr().unwrap().port());
    let backend_task = tokio::spawn(async move {
        let (stream, _) = backend.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let message = socket.next().await.unwrap().unwrap();
        socket.send(message).await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_close());
        socket.flush().await.unwrap();
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_drain, receiver) = watch::channel(false);
    let slots = Arc::new(Semaphore::new(1));
    let edge_task = tokio::spawn(accept(
        listener,
        false,
        test_proxy(config).worker(),
        slots.clone(),
        receiver,
    ));
    let mut request = format!("ws://{address}/socket")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("host", "app.example.com".parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    socket
        .send(Message::Text("through edge".into()))
        .await
        .unwrap();
    assert_eq!(
        socket.next().await.unwrap().unwrap().into_text().unwrap(),
        "through edge"
    );
    assert_eq!(slots.available_permits(), 0);
    socket.close(None).await.unwrap();
    assert!(socket.next().await.unwrap().unwrap().is_close());
    backend_task.await.unwrap();
    edge_task.abort();
}

#[tokio::test]
async fn grpc_uses_h2_upstream_and_preserves_response_trailers() {
    use futures_util::stream;
    use http_body_util::{BodyExt, StreamBody};
    use hyper::body::Frame;

    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = document(backend.local_addr().unwrap().port());
    let backend_task = tokio::spawn(async move {
        let (stream, _) = backend.accept().await.unwrap();
        hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(
                TokioIo::new(stream),
                service_fn(
                    |request: hyper::Request<hyper::body::Incoming>| async move {
                        assert_eq!(request.version(), hyper::Version::HTTP_2);
                        assert_eq!(request.headers()["te"], "trailers");
                        let mut trailers = hyper::HeaderMap::new();
                        trailers.insert("grpc-status", "0".parse().unwrap());
                        let frames = [
                            Frame::data(hyper::body::Bytes::from_static(b"message")),
                            Frame::trailers(trailers),
                        ];
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .header("content-type", "application/grpc")
                                .body(StreamBody::new(stream::iter(
                                    frames.into_iter().map(Ok::<_, Infallible>),
                                )))
                                .unwrap(),
                        )
                    },
                ),
            )
            .await
            .unwrap();
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_drain, receiver) = watch::channel(false);
    let edge_task = tokio::spawn(accept(
        listener,
        false,
        test_proxy(config).worker(),
        Arc::new(Semaphore::new(1)),
        receiver,
    ));
    let tcp = TcpStream::connect(address).await.unwrap();
    let (mut client, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tcp))
            .await
            .unwrap();
    let connection_task = tokio::spawn(connection);
    let response = client
        .send_request(
            hyper::Request::post("http://app.example.com/service/call")
                .header("content-type", "application/grpc")
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response = response.into_body().collect().await.unwrap();
    assert_eq!(response.trailers().unwrap()["grpc-status"], "0");
    assert_eq!(response.to_bytes(), "message");
    backend_task.abort();
    edge_task.abort();
    connection_task.abort();
}

fn test_proxy(config: EdgeConfig) -> Arc<Proxy> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let metrics = Arc::new(EdgeMetrics::new());
    let sources =
        CertificateSources::new(PathBuf::new(), None, None, provider, metrics.clone()).unwrap();
    let snapshot = Snapshot::load(&serde_json::to_vec(&config).unwrap(), &sources).unwrap();
    Arc::new(Proxy::new(
        snapshot,
        AccessLogger::disabled(),
        metrics,
        true,
    ))
}

#[tokio::test]
async fn check_upstreams_honors_explicit_required_list_and_skips_unreachable_routes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live_port = listener.local_addr().unwrap().port();
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let mut config = document(live_port);
    config.routes.push(ProxyRoute {
        name: "dead".into(),
        host: "dead.example.com".into(),
        path_prefix: "/".into(),
        container: "localhost".into(),
        port: dead_port,
        https_redirect: false,
        tls: TlsMode::None,
        basic_auth_user: None,
        basic_auth_hash: None,
        gate: false,
        access_handoff: false,
        access_required: None,
        access_bypass_paths: vec![],
    });
    let proxy = test_proxy(config);
    let snapshot = proxy.routes.load();

    assert!(check_upstreams(&snapshot, &[]).await.is_err());
    assert!(
        check_upstreams(&snapshot, &[format!("localhost:{live_port}")])
            .await
            .is_ok()
    );
    assert!(
        check_upstreams(&snapshot, &[format!("localhost:{dead_port}")])
            .await
            .is_err()
    );
}

#[test]
fn zero_alloc_host_parser_matches_validation_rules() {
    use dymini_panel_edge::http::parse_host_into;
    let mut buf = [0u8; 253];
    assert_eq!(
        parse_host_into("APP.Example.COM:443", &mut buf),
        Some("app.example.com")
    );
    assert_eq!(
        parse_host_into("sub.example.com.", &mut buf),
        Some("sub.example.com")
    );
    assert_eq!(parse_host_into("localhost", &mut buf), None);
    assert_eq!(parse_host_into("-bad.example.com", &mut buf), None);
    assert_eq!(parse_host_into("bad-.example.com", &mut buf), None);
    assert_eq!(parse_host_into("user@app.example.com", &mut buf), None);
    assert_eq!(parse_host_into("app.example.com:99999", &mut buf), None);
    assert_eq!(parse_host_into("*.example.com", &mut buf), None);
}

#[test]
fn remove_hop_headers_fast_path_and_custom_connection_tokens() {
    use dymini_panel_edge::http::remove_hop_headers;
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONNECTION,
        "keep-alive, x-custom-hop".parse().unwrap(),
    );
    headers.insert("x-custom-hop", "drop-me".parse().unwrap());
    headers.insert("x-keep", "stay".parse().unwrap());
    headers.insert("keep-alive", "timeout=5".parse().unwrap());
    remove_hop_headers(&mut headers);
    assert!(!headers.contains_key(http::header::CONNECTION));
    assert!(!headers.contains_key("x-custom-hop"));
    assert!(!headers.contains_key("keep-alive"));
    assert_eq!(headers["x-keep"], "stay");
}

#[tokio::test]
async fn basic_auth_caches_valid_credentials_and_rejects_wrong_ones() {
    use base64::Engine;
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = document(backend.local_addr().unwrap().port());
    config.routes[0].basic_auth_user = Some("owner".into());
    config.routes[0].basic_auth_hash = Some(bcrypt::hash("correct-pass", 4).unwrap());

    let backend_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = backend.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(|_req: hyper::Request<hyper::body::Incoming>| async move {
                            Ok::<_, Infallible>(hyper::Response::new(Full::new(
                                Bytes::from_static(b"ok"),
                            )))
                        }),
                    )
                    .await;
            });
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_drain, receiver) = watch::channel(false);
    let edge_task = tokio::spawn(accept(
        listener,
        false,
        test_proxy(config).worker(),
        Arc::new(Semaphore::new(64)),
        receiver,
    ));

    let client =
        Client::builder(TokioExecutor::new()).build::<_, Empty<Bytes>>(HttpConnector::new());
    let good_auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("owner:correct-pass")
    );
    let bad_auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("owner:wrong-pass")
    );

    let unauth = client
        .request(
            hyper::Request::get(format!("http://{address}/"))
                .header("Host", "app.example.com")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    let wrong = client
        .request(
            hyper::Request::get(format!("http://{address}/"))
                .header("Host", "app.example.com")
                .header("Authorization", &bad_auth)
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);

    // First valid check populates HMAC cache; 20 concurrent requests must all return 200 without 503.
    let first = client
        .request(
            hyper::Request::get(format!("http://{address}/"))
                .header("Host", "app.example.com")
                .header("Authorization", &good_auth)
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), 200);

    let mut handles = Vec::new();
    for _ in 0..20 {
        let client = client.clone();
        let good_auth = good_auth.clone();
        handles.push(tokio::spawn(async move {
            client
                .request(
                    hyper::Request::get(format!("http://{address}/"))
                        .header("Host", "app.example.com")
                        .header("Authorization", &good_auth)
                        .body(Empty::new())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }));
    }
    for h in handles {
        assert_eq!(h.await.unwrap(), 200);
    }
    edge_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn tls_tickets_persist_across_snapshot_reload() {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let metrics = Arc::new(EdgeMetrics::new());
    let sources = CertificateSources::new(PathBuf::new(), None, None, provider, metrics).unwrap();
    let cfg = serde_json::to_vec(&document(8080)).unwrap();
    let s1 = Snapshot::load(&cfg, &sources).unwrap();
    let s2 = Snapshot::load(&cfg, &sources).unwrap();
    assert!(s1.tls.ticketer.enabled());
    assert!(Arc::ptr_eq(&s1.tls.ticketer, &s2.tls.ticketer));
    assert!(Arc::ptr_eq(
        &s1.tls.session_storage,
        &s2.tls.session_storage
    ));
}

#[tokio::test]
async fn sharded_pool_reuses_upstream_connections_across_requests() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let accepts = Arc::new(AtomicUsize::new(0));
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let accepts_bg = accepts.clone();
    let backend_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = backend.accept().await else {
                break;
            };
            accepts_bg.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(|_req: hyper::Request<hyper::body::Incoming>| async move {
                            Ok::<_, Infallible>(hyper::Response::new(Full::new(
                                Bytes::from_static(b"pooled"),
                            )))
                        }),
                    )
                    .await;
            });
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_drain, receiver) = watch::channel(false);
    let edge_task = tokio::spawn(accept(
        listener,
        false,
        test_proxy(document(backend_port)).worker(),
        Arc::new(Semaphore::new(64)),
        receiver,
    ));

    let tcp = TcpStream::connect(address).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    let conn_task = tokio::spawn(conn);
    for _ in 0..25 {
        let resp = sender
            .send_request(
                hyper::Request::get("/pool")
                    .header("Host", "app.example.com")
                    .body(Empty::<Bytes>::new())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.into_body().collect().await.unwrap().to_bytes(),
            "pooled"
        );
    }
    assert!(
        accepts.load(Ordering::Relaxed) <= 4,
        "expected upstream connection reuse, saw {} accepts",
        accepts.load(Ordering::Relaxed)
    );
    conn_task.abort();
    edge_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn in_process_rate_limit_and_access_bypass_avoid_gate_roundtrip() {
    use dymini_panel_core::{EdgeGate, RateKey, RateRule};

    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let backend_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = backend.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(|_req: hyper::Request<hyper::body::Incoming>| async move {
                            Ok::<_, Infallible>(hyper::Response::new(Full::new(
                                Bytes::from_static(b"ok"),
                            )))
                        }),
                    )
                    .await;
            });
        }
    });

    // Deliberately point gate at a closed port to prove neither rate-limited requests
    // nor Access bypass paths touch the remote HTTP gate!
    let dead_gate = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_gate_port = dead_gate.local_addr().unwrap().port();
    drop(dead_gate);

    let mut config = document(backend_port);
    config.routes[0].gate = true;
    config.routes[0].access_required = Some(true);
    config.routes[0].access_bypass_paths = vec!["/public".into()];
    config.gate = Some(EdgeGate {
        secret: "ab".repeat(16),
        panel_container: "localhost".into(),
        panel_port: dead_gate_port,
    });
    config.rate_limits.push(RateRule {
        id: "rule-1".into(),
        host: "app.example.com".into(),
        path_prefix: "/public".into(),
        methods: vec!["GET".into()],
        limit: 2,
        window_secs: 60,
        burst: 0,
        key: RateKey::Ip,
        header_name: String::new(),
    });

    let proxy = test_proxy(config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_drain, receiver) = watch::channel(false);
    let edge_task = tokio::spawn(accept(
        listener,
        false,
        proxy.worker(),
        Arc::new(Semaphore::new(32)),
        receiver,
    ));

    let client =
        Client::builder(TokioExecutor::new()).build::<_, Empty<Bytes>>(HttpConnector::new());
    let call = |path: &str| {
        let client = client.clone();
        let uri = format!("http://{address}{path}");
        async move {
            client
                .request(
                    hyper::Request::get(uri)
                        .header("Host", "app.example.com")
                        .body(Empty::new())
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };

    assert_eq!(call("/public/asset.js").await.status(), 200);
    assert_eq!(call("/public/style.css").await.status(), 200);
    let blocked = call("/public/img.png").await;
    assert_eq!(blocked.status(), 429);
    assert_eq!(blocked.headers()["retry-after"], "60");
    // Non-bypass path still enforces Access gate (502 against dead gate).
    assert_eq!(call("/private").await.status(), 502);

    let stats: serde_json::Value =
        serde_json::from_slice(&proxy.metrics.render_json(0, None)).unwrap();
    assert_eq!(stats["requests"], 4);
    assert_eq!(stats["http_2xx"], 2);
    assert_eq!(stats["rate_limited"], 1);
    assert_eq!(stats["http_5xx"], 1);

    edge_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn in_process_l1_cache_hits_bypasses_and_purges_zero_hop() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use dymini_panel_core::{
        CacheDocument, CachePolicy, CachePurge, CacheRule, CacheSite, RuleAction, RuleMatch,
        RuleMode,
    };

    let origin_hits = Arc::new(AtomicUsize::new(0));
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    let origin_hits_bg = origin_hits.clone();
    let origin_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = origin.accept().await else {
                break;
            };
            let origin_hits = origin_hits_bg.clone();
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let hits = origin_hits.fetch_add(1, Ordering::SeqCst) + 1;
                            async move {
                                let enc = req
                                    .headers()
                                    .get(http::header::ACCEPT_ENCODING)
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("identity")
                                    .to_owned();
                                let mut resp = hyper::Response::new(Full::new(Bytes::from(
                                    format!("hit={hits};enc={enc}"),
                                )));
                                resp.headers_mut().insert(
                                    http::header::CONTENT_TYPE,
                                    http::header::HeaderValue::from_static("text/plain"),
                                );
                                if req.uri().path() == "/assets/session.txt" {
                                    resp.headers_mut().insert(
                                        http::header::SET_COOKIE,
                                        http::header::HeaderValue::from_static("sid=1"),
                                    );
                                }
                                Ok::<_, Infallible>(resp)
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    // Deliberately point the edge route at a closed port (simulating bypassing the
    // external cache container) to prove L1 cache talks directly to `site.upstream`!
    let dead_port = {
        let sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        sock.local_addr().unwrap().port()
    };
    let config = document(dead_port);
    let cache_doc = CacheDocument {
        version: 1,
        memory_max_bytes: Some(4 * 1024 * 1024),
        disk_max_bytes: None,
        sites: vec![CacheSite {
            host: "app.example.com".into(),
            path_prefix: "/".into(),
            upstream: format!("127.0.0.1:{origin_port}"),
            policy: "assets".into(),
        }],
        policies: vec![CachePolicy {
            id: "assets".into(),
            name: "Assets".into(),
            max_object_bytes: Some(1024 * 1024),
            rules: vec![CacheRule {
                name: "assets".into(),
                matcher: RuleMatch {
                    path_prefixes: vec!["/assets/".into()],
                    extensions: vec![],
                    path_glob: None,
                },
                action: RuleAction {
                    mode: RuleMode::Cache,
                    ttl_secs: 60,
                    respect_origin: true,
                    ..Default::default()
                },
            }],
        }],
    };
    let cache = Arc::new(EdgeCache::from_document(cache_doc, None));

    let metrics = Arc::new(EdgeMetrics::new());
    let directory = tempfile::tempdir().unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let sources = CertificateSources::new(
        directory.path().into(),
        None,
        None,
        provider,
        metrics.clone(),
    )
    .unwrap();
    let snapshot = Snapshot::load(&serde_json::to_vec(&config).unwrap(), &sources).unwrap();
    let proxy = Arc::new(Proxy::with_cache(
        snapshot,
        AccessLogger::disabled(),
        metrics,
        true,
        Some(cache.clone()),
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (_drain, receiver) = watch::channel(false);
    let edge_task = tokio::spawn(accept(
        listener,
        false,
        proxy.worker(),
        Arc::new(Semaphore::new(32)),
        receiver,
    ));

    let client =
        Client::builder(TokioExecutor::new()).build::<_, Empty<Bytes>>(HttpConnector::new());

    // 1. First GET -> MISS from origin (hit=1, identity).
    let r1 = client
        .request(
            hyper::Request::get(format!("http://{address}/assets/app.txt"))
                .header("Host", "app.example.com")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), 200);
    assert_eq!(r1.headers()["x-cache"], "MISS");
    assert_eq!(
        r1.into_body().collect().await.unwrap().to_bytes(),
        "hit=1;enc=identity"
    );

    // 2. Second GET -> HIT from L1 cache (origin still at 1!).
    let r2 = client
        .request(
            hyper::Request::get(format!("http://{address}/assets/app.txt"))
                .header("Host", "app.example.com")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), 200);
    assert_eq!(r2.headers()["x-cache"], "HIT");
    assert_eq!(
        r2.into_body().collect().await.unwrap().to_bytes(),
        "hit=1;enc=identity"
    );
    assert_eq!(origin_hits.load(Ordering::SeqCst), 1);

    // 3. Accept-Encoding: gzip, deflate -> separate variant (normalized to `gzip`).
    let r3 = client
        .request(
            hyper::Request::get(format!("http://{address}/assets/app.txt"))
                .header("Host", "app.example.com")
                .header("Accept-Encoding", "gzip, deflate")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.headers()["x-cache"], "MISS");
    assert_eq!(
        r3.into_body().collect().await.unwrap().to_bytes(),
        "hit=2;enc=gzip"
    );

    // 4. Request with Cookie -> BYPASS directly to origin!
    let r4 = client
        .request(
            hyper::Request::get(format!("http://{address}/assets/app.txt"))
                .header("Host", "app.example.com")
                .header("Cookie", "session=abc")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r4.status(), 200);
    assert_eq!(r4.headers()["x-cache"], "BYPASS");
    assert_eq!(origin_hits.load(Ordering::SeqCst), 3);

    // 5. Response with Set-Cookie is never cached.
    let r5 = client
        .request(
            hyper::Request::get(format!("http://{address}/assets/session.txt"))
                .header("Host", "app.example.com")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r5.headers()["x-cache"], "MISS");
    let r6 = client
        .request(
            hyper::Request::get(format!("http://{address}/assets/session.txt"))
                .header("Host", "app.example.com")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r6.headers()["x-cache"], "MISS");
    assert_eq!(origin_hits.load(Ordering::SeqCst), 5);

    // 6. Purge clears cached objects -> next GET hits origin again.
    let removed = cache.purge(&CachePurge {
        host: "app.example.com".into(),
        paths: vec![],
        prefix: None,
        all: true,
    });
    assert_eq!(removed, 2);
    let r7 = client
        .request(
            hyper::Request::get(format!("http://{address}/assets/app.txt"))
                .header("Host", "app.example.com")
                .body(Empty::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r7.headers()["x-cache"], "MISS");
    assert_eq!(origin_hits.load(Ordering::SeqCst), 6);

    assert_eq!(proxy.metrics.cache_hits.load(Ordering::Relaxed), 1);
    assert_eq!(proxy.metrics.cache_misses.load(Ordering::Relaxed), 5);

    edge_task.abort();
    origin_task.abort();
}

#[tokio::test]
async fn thread_per_core_workers_reload_snapshot_and_drain_cleanly() {
    let backend_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = backend_a.local_addr().unwrap().port();
    let backend_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = backend_b.local_addr().unwrap().port();

    let spawn_backend = |listener: TcpListener, label: &'static [u8]| {
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(
                                move |_req: hyper::Request<hyper::body::Incoming>| async move {
                                    Ok::<_, Infallible>(hyper::Response::new(Full::new(
                                        Bytes::from_static(label),
                                    )))
                                },
                            ),
                        )
                        .await;
                });
            }
        })
    };
    let task_a = spawn_backend(backend_a, b"backend-a");
    let task_b = spawn_backend(backend_b, b"backend-b");

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let metrics = Arc::new(EdgeMetrics::new());
    let directory = tempfile::tempdir().unwrap();
    let sources = CertificateSources::new(
        directory.path().into(),
        None,
        None,
        provider,
        metrics.clone(),
    )
    .unwrap();
    let snap_a = Snapshot::load(&serde_json::to_vec(&document(port_a)).unwrap(), &sources).unwrap();
    let proxy = Arc::new(Proxy::new(snap_a, AccessLogger::disabled(), metrics, true));

    // Reserve an ephemeral port, release, then bind 2 SO_REUSEPORT listeners for 2 workers.
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let mut std_listeners = net::bind_std_listeners(addr, 2).unwrap();
    let (drain, drain_rx) = watch::channel(false);

    let mut handles = Vec::new();
    for idx in 0..2 {
        let http_std = Some(std_listeners.remove(0));
        let proxy = proxy.clone();
        let rx = drain_rx.clone();
        handles.push(std::thread::spawn(move || {
            run_worker(idx, None, http_std, None, proxy, 64, rx).unwrap();
        }));
    }

    let client =
        Client::builder(TokioExecutor::new()).build::<_, Empty<Bytes>>(HttpConnector::new());
    let call = || {
        let client = client.clone();
        async move {
            let resp = client
                .request(
                    hyper::Request::get(format!("http://{addr}/"))
                        .header("Host", "app.example.com")
                        .body(Empty::new())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            resp.into_body().collect().await.unwrap().to_bytes()
        }
    };

    for _ in 0..8 {
        assert_eq!(call().await.as_ref(), b"backend-a");
    }

    // Live reload snapshot to backend-b and verify workers pick up the new worker-private copy.
    let snap_b = Snapshot::load(&serde_json::to_vec(&document(port_b)).unwrap(), &sources).unwrap();
    proxy.store_snapshot(snap_b);

    for _ in 0..8 {
        assert_eq!(call().await.as_ref(), b"backend-b");
    }

    // Broadcast graceful drain and confirm both worker threads join cleanly.
    let _ = drain.send(true);
    tokio::task::spawn_blocking(move || {
        for h in handles {
            h.join().unwrap();
        }
    })
    .await
    .unwrap();
    task_a.abort();
    task_b.abort();
}
