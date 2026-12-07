//! Low-level socket2 listener and TCP socket tuning (`SO_REUSEPORT`,
//! high listen backlog, `TCP_NODELAY`, `SO_KEEPALIVE`, Linux `TCP_DEFER_ACCEPT`).

use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::time::Duration;

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use tokio::net::TcpStream;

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

/// Bind `count` non-blocking std TCP listeners on `addr` so each Thread-per-Core
/// worker thread can register its own listener fd directly with its private
/// `current_thread` Tokio epoll reactor.
///
/// When `count > 1` (and `port != 0`), enables `SO_REUSEPORT` on Unix so the
/// kernel hashes incoming 4-tuples directly across workers without accept-queue
/// contention.
pub fn bind_std_listeners(addr: SocketAddr, count: usize) -> Result<Vec<StdTcpListener>> {
    let count = if addr.port() == 0 { 1 } else { count.max(1) };
    let reuse_port = count > 1;
    let mut listeners = Vec::with_capacity(count);
    for _ in 0..count {
        listeners.push(bind_one_std(addr, reuse_port)?);
    }
    Ok(listeners)
}

pub fn bind_one_std(addr: SocketAddr, reuse_port: bool) -> Result<StdTcpListener> {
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
    #[cfg(target_os = "linux")]
    enable_tcp_defer_accept(&socket);

    socket
        .set_nonblocking(true)
        .context("set listener nonblocking")?;
    socket
        .bind(&addr.into())
        .with_context(|| format!("bind TCP listener {addr}"))?;
    socket
        .listen(LISTEN_BACKLOG)
        .with_context(|| format!("listen on {addr}"))?;

    Ok(socket.into())
}

#[cfg(target_os = "linux")]
fn enable_tcp_defer_accept(socket: &Socket) {
    use std::os::fd::AsRawFd;
    let seconds: libc::c_int = 1;
    // SAFETY: valid open TCP socket fd and properly sized `c_int` option value.
    unsafe {
        let _ = libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_DEFER_ACCEPT,
            (&seconds as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}
