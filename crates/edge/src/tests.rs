use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use dymini_panel_core::{EdgeConfig, ProxyRoute, TlsMode};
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
        }],
        certificates: vec![],
        gate: None,
        tunnel_hosts: vec![],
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
    let tunnel_cert = config::tunnel_certificate(&provider).unwrap();
    let bytes = serde_json::to_vec(&config).unwrap();
    let snapshot = Snapshot::load(
        &bytes,
        &CertificateSources {
            custom_dir: directory.path().into(),
            legacy_acme,
            edge_acme: None,
            provider: provider.clone(),
            tunnel_cert,
        },
    )
    .unwrap();
    assert!(snapshot.missing_tls.is_empty());
    assert_eq!(snapshot.acme_hosts.contains_key("app.example.com"), legacy);
    let proxy = Arc::new(Proxy::new(snapshot));
    let cleartext = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let https = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cleartext_address = cleartext.local_addr().unwrap();
    let https_address = https.local_addr().unwrap();
    let (drain, receiver) = watch::channel(false);
    let slots = Arc::new(Semaphore::new(8));
    let http_task = tokio::spawn(accept(
        cleartext,
        false,
        proxy.clone(),
        slots.clone(),
        receiver.clone(),
    ));
    let tls_task = tokio::spawn(accept(https, true, proxy, slots, receiver));

    let client =
        Client::builder(TokioExecutor::new()).build::<_, axum::body::Body>(HttpConnector::new());
    let redirect = client
        .request(
            hyper::Request::get(format!("http://{cleartext_address}/some/path?q=1"))
                .header("Host", "app.example.com")
                .body(axum::body::Body::empty())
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
                .body(axum::body::Body::from(vec![b'a'; 512 * 1024]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let bytes = axum::body::to_bytes(axum::body::Body::new(response.into_body()), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(bytes, vec![b'a'; 512 * 1024]);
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
        test_proxy(config),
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
        test_proxy(config),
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
                .body(axum::body::Body::empty())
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
    let tunnel_cert = config::tunnel_certificate(&provider).unwrap();
    let sources = CertificateSources {
        custom_dir: PathBuf::new(),
        legacy_acme: None,
        edge_acme: None,
        provider,
        tunnel_cert,
    };
    let snapshot = Snapshot::load(&serde_json::to_vec(&config).unwrap(), &sources).unwrap();
    Arc::new(Proxy::new(snapshot))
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
