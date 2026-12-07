mod access_log;
mod acme;
mod body;
mod cache;
mod config;
mod dns;
mod metrics;
mod net;
mod pool;
mod proxy;
mod ratelimit;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use clap::Parser;
use futures_util::{stream, TryStreamExt};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio_rustls::TlsAcceptor;
use tokio_util::task::TaskTracker;

use crate::access_log::{AccessLogMode, AccessLogger};
use crate::cache::EdgeCache;
use crate::config::{CertificateSources, Snapshot};
use crate::metrics::EdgeMetrics;
use crate::proxy::{Peer, Proxy};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const H2_STREAM_WINDOW: u32 = 256 * 1024;
const H2_CONN_WINDOW: u32 = 2 * 1024 * 1024;
const H2_MAX_FRAME_SIZE: u32 = 32 * 1024;
const H2_MAX_SEND_BUF_SIZE: usize = 64 * 1024;
const H2_MAX_CONCURRENT_STREAMS: u32 = 256;
const H1_MAX_BUF_SIZE: usize = 64 * 1024;

#[derive(Parser)]
#[command(version, about = "Rust ingress proxy for Dymini Panel")]
struct Options {
    #[arg(long, required_unless_present = "switch_job")]
    config: Option<PathBuf>,
    #[arg(long, requires = "node_data", hide = true)]
    switch_job: Option<String>,
    #[arg(long, hide = true)]
    node_data: Option<PathBuf>,
    #[arg(long, default_value = dymini_panel_core::TRAEFIK_CERT_DIR)]
    certificate_dir: PathBuf,
    #[arg(long)]
    legacy_acme: Option<PathBuf>,
    #[arg(long)]
    acme_state_dir: Option<PathBuf>,
    #[arg(long)]
    acme_email: Option<String>,
    #[arg(long)]
    require_certificates: bool,
    #[arg(long)]
    check_upstreams: bool,
    #[arg(long)]
    require_upstream: Vec<String>,
    #[arg(long, default_value = "0.0.0.0:8080")]
    http: SocketAddr,
    #[arg(long, default_value = "0.0.0.0:8443")]
    https: SocketAddr,
    #[arg(long)]
    check: bool,
    /// Access log policy: `all`, `errors`, `sample:N`, or `off`.
    /// Defaults to `all` when `RUST_LOG` enables `edge_access=info`, else `off`.
    #[arg(long)]
    access_log: Option<String>,
    /// Optional internal HTTP listener serving Prometheus `/metrics` and JSON `/stats`.
    #[arg(long)]
    metrics_listen: Option<SocketAddr>,
    /// Optional path to `cache/rules.json` enabling the zero-hop in-process L1 HTTP cache.
    #[arg(long)]
    cache_rules: Option<PathBuf>,
    /// Override L1 HTTP cache memory ceiling in bytes (used with `--cache-rules`).
    #[arg(long)]
    cache_memory_bytes: Option<u64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse();
    if let Some(job) = options.switch_job {
        return exec_switch_job(
            &job,
            options.node_data.as_deref().expect("required host data"),
        );
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .json()
        .flatten_event(true)
        .with_ansi(false)
        .init();

    let access_mode = match options.access_log.as_deref() {
        Some(raw) => AccessLogMode::parse(raw)?,
        None => {
            if tracing::enabled!(target: "edge_access", tracing::Level::INFO) {
                AccessLogMode::All
            } else {
                AccessLogMode::Off
            }
        }
    };

    let config = options.config.expect("required Edge config");
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let metrics = Arc::new(EdgeMetrics::new());
    let sources = CertificateSources::new(
        options.certificate_dir,
        options.legacy_acme,
        options.acme_state_dir.clone(),
        provider,
        metrics.clone(),
    )?;
    let bytes = tokio::fs::read(&config)
        .await
        .context("read edge configuration")?;
    let snapshot = Snapshot::load(&bytes, &sources)?;
    if options.require_certificates {
        anyhow::ensure!(
            snapshot.missing_tls.is_empty(),
            "missing TLS certificates for {}",
            snapshot.missing_tls.join(", ")
        );
    }
    if options.check_upstreams {
        check_upstreams(&snapshot, &options.require_upstream).await?;
    }
    if options.check {
        return Ok(());
    }
    let acceptors = std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get)
        })
        .clamp(1, 32);
    let http_listeners =
        net::bind_listeners(options.http, acceptors).context("bind cleartext listeners")?;
    let https_listeners =
        net::bind_listeners(options.https, acceptors).context("bind TLS listeners")?;
    let cache = match options.cache_rules.as_deref() {
        Some(path) => {
            let store = Arc::new(EdgeCache::empty(options.cache_memory_bytes));
            match tokio::fs::read(path).await {
                Ok(raw) => {
                    store
                        .reload_bytes(&raw)
                        .with_context(|| format!("load cache rules from {}", path.display()))?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tracing::info!(path = %path.display(), "cache rules not present yet; watching");
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("read cache rules {}", path.display()));
                }
            }
            Some(store)
        }
        None => None,
    };
    let proxy = Arc::new(Proxy::with_cache(
        snapshot,
        AccessLogger::new(access_mode),
        metrics.clone(),
        options.metrics_listen.is_some(),
        cache.clone(),
    ));
    let (certificate_changed, certificate_revision) = watch::channel(());
    let acme = options.acme_state_dir.map(|directory| {
        tokio::spawn(acme::maintain(
            proxy.clone(),
            directory,
            options.acme_email,
            certificate_changed,
        ))
    });
    let reload = tokio::spawn(reload(
        config,
        sources,
        bytes,
        proxy.clone(),
        certificate_revision,
    ));
    let cache_reload = match (options.cache_rules, cache.clone()) {
        (Some(path), Some(store)) => Some(tokio::spawn(reload_cache(path, store))),
        _ => None,
    };
    let (drain, receiver) = watch::channel(false);
    let metrics_task = options.metrics_listen.map(|addr| {
        let proxy_ref = proxy.clone();
        let dropped_fn: Arc<dyn Fn() -> u64 + Send + Sync> =
            Arc::new(move || proxy_ref.access_log.dropped());
        tokio::spawn(metrics::serve_metrics(
            addr,
            metrics.clone(),
            cache.clone(),
            dropped_fn,
            receiver.clone(),
        ))
    });
    let slots = Arc::new(Semaphore::new(16_384));
    let mut listener_tasks = tokio::task::JoinSet::new();
    for listener in http_listeners {
        listener_tasks.spawn(accept(
            listener,
            false,
            proxy.clone(),
            slots.clone(),
            receiver.clone(),
        ));
    }
    for listener in https_listeners {
        listener_tasks.spawn(accept(
            listener,
            true,
            proxy.clone(),
            slots.clone(),
            receiver.clone(),
        ));
    }
    tracing::info!(
        http = %options.http,
        https = %options.https,
        acceptors,
        access_log = ?access_mode,
        "edge ready"
    );
    let listeners = tokio::select! {
        Some(result) = listener_tasks.join_next() => {
            result.context("listener exited").and_then(|result| result)
        }
        result = shutdown_signal() => result,
    };
    reload.abort();
    if let Some(cache_reload) = cache_reload {
        cache_reload.abort();
    }
    if let Some(acme) = acme {
        acme.abort();
    }
    if let Some(metrics_task) = metrics_task {
        metrics_task.abort();
    }
    let _ = drain.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(15), async {
        while listener_tasks.join_next().await.is_some() {}
    })
    .await;
    proxy.access_log.shutdown();
    listeners
}

/// Forward `--switch-job` invocations to the separate `dymini-edge-switch` binary
/// so the proxy binary stays slim without linking Docker/HTTP client crates,
/// while remaining 100% compatible with panels launching the Edge container image.
fn exec_switch_job(job: &str, host_data: &std::path::Path) -> Result<()> {
    let mut candidates = Vec::with_capacity(3);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("dymini-edge-switch"));
        }
    }
    candidates.push(PathBuf::from("/usr/local/bin/dymini-edge-switch"));
    candidates.push(PathBuf::from("dymini-edge-switch"));

    let binary = candidates
        .into_iter()
        .find(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("dymini-edge-switch"));

    let mut command = std::process::Command::new(&binary);
    command
        .arg("--switch-job")
        .arg(job)
        .arg("--node-data")
        .arg(host_data);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        Err(anyhow::Error::new(error).context(format!("exec switch helper {}", binary.display())))
    }
    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .with_context(|| format!("run switch helper {}", binary.display()))?;
        anyhow::ensure!(status.success(), "switch helper exited with {status}");
        Ok(())
    }
}

async fn check_upstreams(snapshot: &Snapshot, required: &[String]) -> Result<()> {
    let mut upstreams = std::collections::HashSet::new();
    if required.is_empty() {
        for host in snapshot.hosts.values() {
            upstreams.extend(
                host.paths
                    .iter()
                    .chain(&host.handoff)
                    .map(|route| route.upstream.clone()),
            );
        }
    } else {
        for item in required {
            let authority: http::uri::Authority = item
                .parse()
                .with_context(|| format!("invalid required upstream {item}"))?;
            upstreams.insert(authority);
        }
        for host in snapshot.hosts.values() {
            if let Some(handoff) = &host.handoff {
                upstreams.insert(handoff.upstream.clone());
            }
        }
    }
    if let Some(gate) = snapshot.gate.as_ref() {
        let authority: http::uri::Authority = gate
            .upstream
            .authority_string()
            .parse()
            .context("invalid gate upstream authority")?;
        upstreams.insert(authority);
    }
    stream::iter(upstreams.into_iter().map(|upstream| {
        Ok(async move {
            let address = (
                upstream.host().to_owned(),
                upstream.port_u16().context("missing upstream port")?,
            );
            tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(address))
                .await
                .with_context(|| format!("upstream {upstream} timed out"))?
                .with_context(|| format!("upstream {upstream} is unavailable"))?;
            Ok::<_, anyhow::Error>(())
        })
    }))
    .try_buffer_unordered(16)
    .try_for_each(|()| async { Ok(()) })
    .await
}

#[derive(PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

async fn fingerprint(path: &std::path::Path) -> Option<FileFingerprint> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    Some(FileFingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino,
    })
}

async fn reload(
    path: PathBuf,
    sources: CertificateSources,
    mut active: Vec<u8>,
    proxy: Arc<Proxy>,
    mut certificate_revision: watch::Receiver<()>,
) {
    let mut rejected = None;
    let mut refresh_certificates = false;
    let mut last_fp = fingerprint(&path).await;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        refresh_certificates |= certificate_revision.has_changed().unwrap_or(false);
        certificate_revision.borrow_and_update();
        let current_fp = fingerprint(&path).await;
        if !refresh_certificates && current_fp.is_some() && current_fp == last_fp {
            continue;
        }
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        if bytes == active && !refresh_certificates {
            last_fp = current_fp;
            continue;
        }
        let candidate = bytes.clone();
        let sources = sources.clone();
        match tokio::task::spawn_blocking(move || Snapshot::load(&candidate, &sources)).await {
            Ok(Ok(snapshot)) => {
                proxy.routes.store(Arc::new(snapshot));
                tracing::info!("edge configuration reloaded");
                active = bytes;
                last_fp = current_fp;
                rejected = None;
                refresh_certificates = false;
            }
            Ok(Err(error)) => {
                last_fp = current_fp;
                if rejected.as_ref() != Some(&bytes) {
                    tracing::warn!(%error, "edge configuration rejected");
                    rejected = Some(bytes);
                }
            }
            Err(error) => tracing::warn!(%error, "edge reload task failed"),
        }
    }
}

async fn reload_cache(path: PathBuf, cache: Arc<EdgeCache>) {
    let mut last_fp = fingerprint(&path).await;
    let mut rejected: Option<Vec<u8>> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let current_fp = fingerprint(&path).await;
        if current_fp.is_none() || current_fp == last_fp {
            continue;
        }
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        match cache.reload_bytes(&bytes) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "edge cache rules reloaded");
                last_fp = current_fp;
                rejected = None;
            }
            Err(error) => {
                last_fp = current_fp;
                if rejected.as_ref() != Some(&bytes) {
                    tracing::warn!(%error, "edge cache rules rejected");
                    rejected = Some(bytes);
                }
            }
        }
    }
}

async fn accept(
    listener: TcpListener,
    tls: bool,
    proxy: Arc<Proxy>,
    slots: Arc<Semaphore>,
    mut drain: watch::Receiver<bool>,
) -> Result<()> {
    let tracker = TaskTracker::new();
    loop {
        tokio::select! {
            biased;
            _ = drain.changed() => break,
            accepted = listener.accept() => {
                let (stream, address) = accepted?;
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let proxy = proxy.clone();
                let drain = drain.clone();
                let ip = address.ip().to_canonical();
                tracker.spawn(async move {
                    proxy
                        .metrics
                        .active_connections
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    struct ConnGuard(Arc<EdgeMetrics>);
                    impl Drop for ConnGuard {
                        fn drop(&mut self) {
                            self.0
                                .active_connections
                                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    let _conn_guard = ConnGuard(proxy.metrics.clone());
                    net::configure_tcp_stream(&stream);
                    if tls {
                        serve_tls(stream, ip, permit, proxy, drain).await;
                    } else {
                        let peer = Arc::new(Peer::new(ip, None, permit));
                        serve_cleartext(stream, peer, proxy, drain).await;
                    }
                });
            }
        }
    }
    drop(listener);
    tracker.close();
    tracker.wait().await;
    Ok(())
}

async fn serve_tls(
    stream: TcpStream,
    ip: std::net::IpAddr,
    permit: tokio::sync::OwnedSemaphorePermit,
    proxy: Arc<Proxy>,
    drain: watch::Receiver<bool>,
) {
    let tls = proxy.routes.load().tls.clone();
    let Ok(Ok(stream)) = tokio::time::timeout(
        Duration::from_secs(5),
        TlsAcceptor::from(tls).accept(stream),
    )
    .await
    else {
        return;
    };
    let Some(sni) = stream
        .get_ref()
        .1
        .server_name()
        .map(|name| Arc::<str>::from(name.to_ascii_lowercase()))
    else {
        return;
    };
    let is_h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    let peer = Arc::new(Peer::new(ip, Some(sni), permit));
    if is_h2 {
        serve_http2(stream, peer, proxy, drain).await;
    } else {
        serve_http1(stream, peer, proxy, drain).await;
    }
}

async fn serve_cleartext(
    stream: TcpStream,
    peer: Arc<Peer>,
    proxy: Arc<Proxy>,
    mut drain: watch::Receiver<bool>,
) {
    let service = service_fn(move |request| {
        let proxy = proxy.clone();
        let peer = peer.clone();
        async move { Ok::<_, Infallible>(proxy.serve(request, &peer).await) }
    });
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .pipeline_flush(true)
        .writev(true)
        .max_buf_size(H1_MAX_BUF_SIZE);
    builder
        .http2()
        .timer(TokioTimer::new())
        .initial_stream_window_size(H2_STREAM_WINDOW)
        .initial_connection_window_size(H2_CONN_WINDOW)
        .adaptive_window(true)
        .max_frame_size(H2_MAX_FRAME_SIZE)
        .max_send_buf_size(H2_MAX_SEND_BUF_SIZE)
        .max_concurrent_streams(H2_MAX_CONCURRENT_STREAMS)
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(15));
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
    tokio::pin!(connection);
    tokio::select! {
        _ = &mut connection => {}
        _ = drain.changed() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

async fn serve_http1(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: Arc<Peer>,
    proxy: Arc<Proxy>,
    mut drain: watch::Receiver<bool>,
) {
    let service = service_fn(move |request| {
        let proxy = proxy.clone();
        let peer = peer.clone();
        async move { Ok::<_, Infallible>(proxy.serve(request, &peer).await) }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .pipeline_flush(true)
        .writev(true)
        .max_buf_size(H1_MAX_BUF_SIZE);
    let connection = builder
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    tokio::pin!(connection);
    tokio::select! {
        _ = &mut connection => {}
        _ = drain.changed() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

async fn serve_http2(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: Arc<Peer>,
    proxy: Arc<Proxy>,
    mut drain: watch::Receiver<bool>,
) {
    let service = service_fn(move |request| {
        let proxy = proxy.clone();
        let peer = peer.clone();
        async move { Ok::<_, Infallible>(proxy.serve(request, &peer).await) }
    });
    let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
    builder
        .timer(TokioTimer::new())
        .initial_stream_window_size(H2_STREAM_WINDOW)
        .initial_connection_window_size(H2_CONN_WINDOW)
        .adaptive_window(true)
        .max_frame_size(H2_MAX_FRAME_SIZE)
        .max_send_buf_size(H2_MAX_SEND_BUF_SIZE)
        .max_concurrent_streams(H2_MAX_CONCURRENT_STREAMS)
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(15));
    let connection = builder.serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    tokio::select! {
        _ = &mut connection => {}
        _ = drain.changed() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

async fn shutdown_signal() -> Result<()> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = sigterm.recv() => {},
    }
    Ok(())
}

#[cfg(test)]
mod tests;
