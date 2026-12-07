//! Low-level socket2 listener and TCP socket tuning (`SO_REUSEPORT`,
//! high listen backlog, `TCP_NODELAY`, `SO_KEEPALIVE`, `TCP_FASTOPEN`).

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use tokio::net::{TcpListener, TcpStream};

const LISTEN_BACKLOG: i32 = 8192;

#[inline]
pub fn configure_tcp_stream(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock = SockRef::from(stream);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10));
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    let keepalive = keepalive.with_retries(3);
    let _ = sock.set_tcp_keepalive(&keepalive);
}

/// Bind `count` TCP listeners on `addr`. When `count > 1` (and `port != 0`),
/// enables `SO_REUSEPORT` on Unix so the Linux kernel hashes incoming
/// connections across workers without accept-queue contention.
pub fn bind_listeners(addr: SocketAddr, count: usize) -> Result<Vec<TcpListener>> {
    let count = if addr.port() == 0 { 1 } else { count.max(1) };
    let reuse_port = count > 1;
    let mut listeners = Vec::with_capacity(count);
    for _ in 0..count {
        listeners.push(bind_one(addr, reuse_port)?);
    }
    Ok(listeners)
}

pub fn bind_one(addr: SocketAddr, reuse_port: bool) -> Result<TcpListener> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .with_context(|| format!("create TCP socket for {addr}"))?;
    socket.set_reuse_address(true).context("set SO_REUSEADDR")?;
    #[cfg(unix)]
    if reuse_port {
        socket.set_reuse_port(true).context("set SO_REUSEPORT")?;
    }
    #[cfg(not(unix))]
    let _ = reuse_port;

    if addr.is_ipv6() {
        let _ = socket.set_only_v6(false);
    }

    let _ = socket.set_tcp_nodelay(true);

    socket
        .set_nonblocking(true)
        .context("set listener nonblocking")?;
    socket
        .bind(&addr.into())
        .with_context(|| format!("bind TCP listener {addr}"))?;
    socket
        .listen(LISTEN_BACKLOG)
        .with_context(|| format!("listen on {addr}"))?;

    let std_listener: std::net::TcpListener = socket.into();
    TcpListener::from_std(std_listener).context("wrap TcpListener in Tokio")
}
