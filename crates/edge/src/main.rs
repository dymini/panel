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
mod runtime;

use std::convert::Infallible;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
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
use tokio::sync::{mpsc, watch, Semaphore};
use tokio_rustls::TlsAcceptor;
use tokio_util::task::TaskTracker;

use crate::access_log::{AccessLogMode, AccessLogger};
use crate::cache::EdgeCache;
use crate::config::{CertificateSources, Snapshot};
use crate::metrics::EdgeMetrics;
use crate::proxy::{Peer, Proxy, WorkerProxy};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const H2_STREAM_WINDOW: u32 = 512 * 1024;
const H2_CONN_WINDOW: u32 = 4 * 1024 * 1024;
const H2_MAX_FRAME_SIZE: u32 = 32 * 1024;
const H2_MAX_SEND_BUF_SIZE: usize = 128 * 1024;
const H2_MAX_CONCURRENT_STREAMS: u32 = 256;
const H1_MAX_BUF_SIZE: usize = 128 * 1024;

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
    /// Number of Thread-per-Core worker threads (defaults to cgroup/affinity CPU count).
    #[arg(long)]
    workers: Option<usize>,
    /// Disable Linux CPU core affinity pinning for worker threads.
    #[arg(long)]
    no_pin: bool,
}

fn main() -> Result<()> {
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

    let control_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name("edge-control")
        .max_blocking_threads(4)
        .build()
        .context("build edge control runtime")?;
    control_rt.block_on(run(options, access_mode))
}

async fn run(options: Options, access_mode: AccessLogMode) -> Result<()> {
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

    let workers = runtime::resolve_worker_count(options.workers);
    let allowed_cpus = if options.no_pin {
        Vec::new()
    } else {
        runtime::allowed_cpus()
    };
    let http_listeners =
        net::bind_std_listeners(options.http, workers).context("bind cleartext listeners")?;
    let https_listeners =
        net::bind_std_listeners(options.https, workers).context("bind TLS listeners")?;
    let active_workers = http_listeners.len().max(https_listeners.len()).max(1);
    let mut http_iter = http_listeners.into_iter();
    let mut https_iter = https_listeners.into_iter();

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

    let per_worker_slots = (16_384 / active_workers).max(256);
    let (err_tx, mut err_rx) = mpsc::channel::<anyhow::Error>(active_workers);
    let mut handles = Vec::with_capacity(active_workers);
    let mut pinned_count = 0usize;
    for idx in 0..active_workers {
        let http_std = http_iter.next();
        let https_std = https_iter.next();
        let pin_cpu = if !allowed_cpus.is_empty() {
            pinned_count += 1;
            Some(allowed_cpus[idx % allowed_cpus.len()])
        } else {
            None
        };
        let proxy = proxy.clone();
        let drain_rx = receiver.clone();
        let err_tx = err_tx.clone();
        let handle = std::thread::Builder::new()
            .name(format!("edge-worker-{idx}"))
            .spawn(move || {
                if let Err(err) = run_worker(
                    idx,
                    pin_cpu,
                    http_std,
                    https_std,
                    proxy,
                    per_worker_slots,
                    drain_rx,
                ) {
                    let _ = err_tx.blocking_send(err);
                }
            })
            .with_context(|| format!("spawn edge worker {idx}"))?;
        handles.push(handle);
    }
    drop(err_tx);

    tracing::info!(
        http = %options.http,
        https = %options.https,
        workers = active_workers,
        pinned = pinned_count,
        access_log = ?access_mode,
        "edge ready"
    );

    let exit_result = tokio::select! {
        Some(err) = err_rx.recv() => Err(err),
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
    let _ = tokio::task::spawn_blocking(move || {
        for handle in handles {
            let _ = handle.join();
        }
    })
    .await;
    proxy.access_log.shutdown();
    exit_result
}

fn run_worker(
    idx: usize,
    pin_cpu: Option<usize>,
    http_std: Option<StdTcpListener>,
    https_std: Option<StdTcpListener>,
    proxy: Arc<Proxy>,
    max_connections: usize,
    drain: watch::Receiver<bool>,
) -> Result<()> {
    if let Some(cpu) = pin_cpu {
        let _ = runtime::pin_current_thread(cpu);
    }
    // Allocate worker-private snapshot and pool inside the pinned worker thread
    // so mimalloc backs all hot-path data on this core's local heap.
    let worker_proxy = proxy.worker();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name(format!("edge-worker-{idx}"))
        .max_blocking_threads(4)
        .build()
        .with_context(|| format!("build worker {idx} current_thread runtime"))?;

    rt.block_on(async move {
        let slots = Arc::new(Semaphore::new(max_connections));
        let mut tasks = tokio::task::JoinSet::new();
        if let Some(std_listener) = http_std {
            let listener =
                TcpListener::from_std(std_listener).context("register worker HTTP listener")?;
            tasks.spawn(accept(
                listener,
                false,
                worker_proxy.clone(),
                slots.clone(),
                drain.clone(),
            ));
        }
        if let Some(std_listener) = https_std {
            let listener =
                TcpListener::from_std(std_listener).context("register worker HTTPS listener")?;
            tasks.spawn(accept(listener, true, worker_proxy, slots, drain.clone()));
        }
        let mut drain_wait = drain;
        let result = tokio::select! {
            Some(res) = tasks.join_next() => {
                res.context("worker listener exited").and_then(|r| r)
            }
            _ = drain_wait.changed() => Ok(()),
        };
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
        result
    })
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
                proxy.store_snapshot(snapshot);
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
    proxy: Arc<WorkerProxy>,
    slots: Arc<Semaphore>,
    mut drain: watch::Receiver<bool>,
) -> Result<()> {
    let tracker = TaskTracker::new();
    let track_conns = proxy.shared.metrics_enabled;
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
                    struct ConnGuard(Option<Arc<EdgeMetrics>>);
                    impl Drop for ConnGuard {
                        fn drop(&mut self) {
                            if let Some(metrics) = &self.0 {
                                metrics
                                    .active_connections
                                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    let _conn_guard = if track_conns {
                        proxy
                            .shared
                            .metrics
                            .active_connections
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        ConnGuard(Some(proxy.shared.metrics.clone()))
                    } else {
                        ConnGuard(None)
                    };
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
    proxy: Arc<WorkerProxy>,
    drain: watch::Receiver<bool>,
) {
    let tls = proxy.tls_config();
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
    proxy: Arc<WorkerProxy>,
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
    proxy: Arc<WorkerProxy>,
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
    proxy: Arc<WorkerProxy>,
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
