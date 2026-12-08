//! stun-server: a STUN Binding server on UDP and TCP, built on `rtci_stun::server`.
//!
//! It answers Binding requests with the address they came from (RFC 8489), which is all a
//! WebRTC client needs from a `stun:` entry in its `iceServers` to learn its server-reflexive
//! address. It is not a TURN server: nothing is relayed.
//!
//! ```text
//! cargo run --example stun-server                          # UDP and TCP on 0.0.0.0:3478
//! cargo run --example stun-server -- --udp 0.0.0.0:3478 --udp [::]:3478 \
//!     --tcp 0.0.0.0:3478 --tcp [::]:3478                   # IPv4 and IPv6
//! ```
//!
//! IPv6 listeners are IPv6-only, so an IPv4 and an IPv6 listener can share a port. Each source
//! address (each /64 for IPv6) is answered at most `--burst` times at once and `--rate` times
//! a second after that; `RUST_LOG=debug` logs every request.
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use log::{debug, info, warn};
use rtci::stun::server::{
    BindingServer, DEFAULT_MAX_STREAM_MESSAGE, PerSourceRateLimiter, RateLimiter,
    stream_message_len,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Semaphore;

#[derive(Parser, Debug)]
#[command(name = "stun-server")]
#[command(about = "A STUN Binding server (RFC 8489) on UDP and TCP")]
struct Cli {
    /// A UDP address to listen on (repeat for more). Default: 0.0.0.0:3478.
    #[arg(long = "udp", value_name = "ADDR")]
    udp: Vec<SocketAddr>,
    /// A TCP address to listen on (repeat for more). Default: 0.0.0.0:3478.
    #[arg(long = "tcp", value_name = "ADDR")]
    tcp: Vec<SocketAddr>,
    /// Listen on UDP only (no TCP listener unless --tcp is given).
    #[arg(long)]
    udp_only: bool,
    /// The SOFTWARE attribute of the responses.
    #[arg(long, default_value = "rtci")]
    software: String,
    /// Send no SOFTWARE attribute.
    #[arg(long)]
    no_software: bool,
    /// Requests a source may send at once.
    #[arg(long, default_value_t = PerSourceRateLimiter::DEFAULT_BURST)]
    burst: u32,
    /// Requests a second a source may send after its burst.
    #[arg(long, default_value_t = PerSourceRateLimiter::DEFAULT_PER_SECOND)]
    rate: u32,
    /// Sources tracked by the rate limiter.
    #[arg(long, default_value_t = PerSourceRateLimiter::DEFAULT_MAX_SOURCES)]
    max_sources: usize,
    /// Open TCP connections at most.
    #[arg(long, default_value_t = 1024)]
    max_connections: usize,
    /// Seconds a TCP connection may stay idle.
    #[arg(long, default_value_t = 60)]
    idle_timeout: u64,
}

type Limiter = Arc<Mutex<PerSourceRateLimiter>>;

/// One answer, or none, under the shared limiter.
fn answer(
    server: &BindingServer,
    limiter: &Limiter,
    message: &[u8],
    from: SocketAddr,
) -> Option<Vec<u8>> {
    let mut limiter = limiter
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let limiter: &mut dyn RateLimiter = &mut *limiter;
    let response = server.handle_limited(message, from, Instant::now(), limiter);
    debug!(
        "{from}: {} bytes, {}",
        message.len(),
        if response.is_some() {
            "answered"
        } else {
            "dropped"
        }
    );
    response
}

/// A socket bound to `addr`; an IPv6 one is IPv6-only, so it can share its port with an IPv4
/// one.
fn bind(addr: SocketAddr, kind: Type, protocol: Protocol) -> Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), kind, Some(protocol))?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    if kind == Type::STREAM {
        socket.set_reuse_address(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    Ok(socket)
}

async fn serve_udp(socket: UdpSocket, server: Arc<BindingServer>, limiter: Limiter) {
    // A Binding request is far smaller; a larger datagram arrives truncated and is dropped.
    let mut buf = vec![0u8; 2048];
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            Err(e) => {
                // An ICMP error from an earlier send can surface here; keep serving.
                debug!("udp receive: {e}");
                continue;
            }
        };
        if let Some(response) = answer(&server, &limiter, &buf[..n], from)
            && let Err(e) = socket.send_to(&response, from).await
        {
            debug!("udp send to {from}: {e}");
        }
    }
}

/// STUN over TCP on a STUN-only port: messages back to back, no other framing (RFC 8489
/// section 6.2.2). The connection is closed on anything that is not STUN, on a message
/// longer than a Binding request needs, and after `idle` without a whole message.
async fn serve_connection(
    mut stream: TcpStream,
    from: SocketAddr,
    server: Arc<BindingServer>,
    limiter: Limiter,
    idle: Duration,
) {
    let mut buf: Vec<u8> = Vec::with_capacity(DEFAULT_MAX_STREAM_MESSAGE);
    let mut chunk = [0u8; 1024];
    loop {
        // Answer every whole message already buffered.
        loop {
            match stream_message_len(&buf, DEFAULT_MAX_STREAM_MESSAGE) {
                Ok(Some(len)) if buf.len() >= len => {
                    let response = answer(&server, &limiter, &buf[..len], from);
                    buf.drain(..len);
                    if let Some(response) = response
                        && stream.write_all(&response).await.is_err()
                    {
                        return;
                    }
                }
                Ok(_) => break,
                Err(e) => {
                    debug!("tcp {from}: {e}; closing");
                    return;
                }
            }
        }
        match tokio::time::timeout(idle, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => {
                debug!("tcp {from}: idle; closing");
                return;
            }
        }
    }
}

async fn serve_tcp(
    listener: TcpListener,
    server: Arc<BindingServer>,
    limiter: Limiter,
    connections: Arc<Semaphore>,
    idle: Duration,
) {
    loop {
        let (stream, from) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!("tcp accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(permit) = connections.clone().try_acquire_owned() else {
            debug!("tcp {from}: too many connections; refused");
            continue;
        };
        let (server, limiter) = (server.clone(), limiter.clone());
        tokio::spawn(async move {
            serve_connection(stream, from, server, limiter, idle).await;
            drop(permit);
        });
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut cli = Cli::parse();
    let default: SocketAddr = ([0, 0, 0, 0], rtci::stun::DEFAULT_PORT).into();
    if cli.udp.is_empty() {
        cli.udp.push(default);
    }
    if cli.tcp.is_empty() && !cli.udp_only {
        cli.tcp.push(default);
    }

    let software = (!cli.no_software).then(|| cli.software.clone());
    let server = Arc::new(
        BindingServer::new()
            .with_software(software)
            .context("--software")?,
    );
    let limiter: Limiter = Arc::new(Mutex::new(PerSourceRateLimiter::new(
        cli.burst,
        cli.rate,
        cli.max_sources,
    )));
    let connections = Arc::new(Semaphore::new(cli.max_connections));
    let idle = Duration::from_secs(cli.idle_timeout);

    let mut tasks = tokio::task::JoinSet::new();
    for addr in &cli.udp {
        let socket =
            bind(*addr, Type::DGRAM, Protocol::UDP).with_context(|| format!("udp {addr}"))?;
        let socket = UdpSocket::from_std(socket.into())?;
        info!("STUN over UDP on {}", socket.local_addr()?);
        tasks.spawn(serve_udp(socket, server.clone(), limiter.clone()));
    }
    for addr in &cli.tcp {
        let socket =
            bind(*addr, Type::STREAM, Protocol::TCP).with_context(|| format!("tcp {addr}"))?;
        socket.listen(1024)?;
        let listener = TcpListener::from_std(socket.into())?;
        info!("STUN over TCP on {}", listener.local_addr()?);
        tasks.spawn(serve_tcp(
            listener,
            server.clone(),
            limiter.clone(),
            connections.clone(),
            idle,
        ));
    }

    tokio::select! {
        _ = tokio::signal::ctrl_c() => info!("stopping"),
        _ = tasks.join_next() => warn!("a listener stopped"),
    }
    Ok(())
}
