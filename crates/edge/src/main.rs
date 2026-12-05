mod acme;
mod config;
mod proxy;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use crate::config::{CertificateSources, Snapshot};
use crate::proxy::{Peer, Proxy};

#[derive(Parser)]
#[command(version, about = "Rust ingress proxy for Dymini Panel")]
struct Options {
    #[arg(long)]
    config: PathBuf,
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
    #[arg(long, default_value = "0.0.0.0:8080")]
    http: SocketAddr,
    #[arg(long, default_value = "0.0.0.0:8443")]
    https: SocketAddr,
    #[arg(long)]
    check: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .json()
        .flatten_event(true)
        .with_ansi(false)
        .init();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let sources = CertificateSources {
        tunnel_cert: config::tunnel_certificate(&provider)?,
        custom_dir: options.certificate_dir,
        legacy_acme: options.legacy_acme,
        edge_acme: options.acme_state_dir.clone(),
        provider,
    };
    let bytes = tokio::fs::read(&options.config)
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
    if options.check {
        return Ok(());
    }
    let http = TcpListener::bind(options.http)
        .await
        .context("bind cleartext listener")?;
    let https = TcpListener::bind(options.https)
        .await
        .context("bind TLS listener")?;
    let proxy = Arc::new(Proxy::new(snapshot));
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
        options.config,
        sources,
        bytes,
        proxy.clone(),
        certificate_revision,
    ));
    let (drain, receiver) = watch::channel(false);
    let slots = Arc::new(Semaphore::new(16_384));
    let mut cleartext = tokio::spawn(accept(
        http,
        false,
        proxy.clone(),
        slots.clone(),
        receiver.clone(),
    ));
    let mut encrypted = tokio::spawn(accept(https, true, proxy, slots, receiver));
    tracing::info!(http = %options.http, https = %options.https, "edge ready");
    let listeners = tokio::select! {
        result = &mut cleartext => result.context("HTTP listener exited").and_then(|result| result),
        result = &mut encrypted => result.context("HTTPS listener exited").and_then(|result| result),
        result = shutdown_signal() => result,
    };
    reload.abort();
    if let Some(acme) = acme {
        acme.abort();
    }
    let _ = drain.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(15), async {
        if !cleartext.is_finished() {
            let _ = cleartext.await;
        }
        if !encrypted.is_finished() {
            let _ = encrypted.await;
        }
    })
    .await;
    listeners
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
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        refresh_certificates |= certificate_revision.has_changed().unwrap_or(false);
        certificate_revision.borrow_and_update();
        let Ok(bytes) = tokio::fs::read(&path).await else {
            continue;
        };
        if bytes == active && !refresh_certificates {
            continue;
        }
        let candidate = bytes.clone();
        let sources = sources.clone();
        match tokio::task::spawn_blocking(move || Snapshot::load(&candidate, &sources)).await {
            Ok(Ok(snapshot)) => {
                proxy.routes.store(Arc::new(snapshot));
                tracing::info!("edge configuration reloaded");
                active = bytes;
                rejected = None;
                refresh_certificates = false;
            }
            Ok(Err(error)) => {
                if rejected.as_ref() != Some(&bytes) {
                    tracing::warn!(%error, "edge configuration rejected");
                    rejected = Some(bytes);
                }
            }
            Err(error) => tracing::warn!(%error, "edge reload task failed"),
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
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = drain.changed() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => {
                let (stream, address) = accepted?;
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let proxy = proxy.clone();
                let drain = drain.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    let _ = stream.set_nodelay(true);
                    let peer = Peer { address: address.ip().to_canonical(), server_name: None };
                    if tls {
                        serve_tls(stream, peer, proxy, drain).await;
                    } else {
                        serve_connection(stream, peer, proxy, drain).await;
                    }
                });
            }
        }
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
    Ok(())
}

async fn serve_tls(
    stream: TcpStream,
    mut peer: Peer,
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
    peer.server_name = stream.get_ref().1.server_name().map(Arc::from);
    if peer.server_name.is_some() {
        serve_connection(stream, peer, proxy, drain).await;
    }
}

async fn serve_connection(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: Peer,
    proxy: Arc<Proxy>,
    mut drain: watch::Receiver<bool>,
) {
    let service = service_fn(move |request| {
        let proxy = proxy.clone();
        let peer = peer.clone();
        async move { Ok::<_, Infallible>(proxy.serve(request, &peer).await) }
    });
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10));
    builder
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(128);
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
