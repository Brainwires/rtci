//! turn-server: a TURN server (RFC 8656) on UDP and TCP, built on `rtci_turn::server`.
//!
//! The protocol, the credentials and the hardening are the sans-I/O core's
//! (`rtci::turn::server::Server`); this program owns the sockets: client listeners, one UDP
//! relay socket per allocation in a port range, and the timer. One task runs the core; every
//! socket task hands it what arrives over a channel, and it sends what the core returns.
//!
//! ```text
//! cargo run --release --example turn-server -- --config turnserver.conf
//! cargo run --release --example turn-server -- --listening-ip 203.0.113.10 \
//!     --realm example.org --use-auth-secret --static-auth-secret-file /etc/turn/secret
//! ```
//!
//! Options are coturn's names, on the command line (`--name value`) or in a file of
//! `name=value` lines (`--config`); see `examples/turn-server/README.md` and
//! `docs/turn-server.md`. The REST secret comes from a file, the environment
//! (`RTCI_TURN_STATIC_AUTH_SECRET`) or the configuration file, and is never logged.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, info, warn};
use rtci::turn::server::{
    AddressFamily, FiveTuple, IpRange, MAX_STREAM_FRAME, Output, RelayId, Server, ServerConfig,
    ServerEvent, TransportProtocol, stream_frame_len,
};
use rtci::turn::{self as turn};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;

/// The environment variable the REST secret may come from.
const SECRET_ENV: &str = "RTCI_TURN_STATIC_AUTH_SECRET";
/// The largest UDP datagram read from a client or a peer.
const MAX_DATAGRAM: usize = 65_536;

/// Everything the configuration says, after the file and the command line are read.
#[derive(Debug)]
struct Settings {
    listening_ips: Vec<IpAddr>,
    listening_port: u16,
    udp: bool,
    tcp: bool,
    relay_ips: Vec<IpAddr>,
    /// Public address for a relay (or listening) address behind a NAT: (public, private).
    external_ips: Vec<(IpAddr, Option<IpAddr>)>,
    min_port: u16,
    max_port: u16,
    max_connections: usize,
    idle_timeout: Duration,
    metrics_interval: Duration,
    config: ServerConfig,
}

/// One `name[=value]` option, from the command line or the file.
fn apply(
    settings: &mut Settings,
    name: &str,
    value: Option<&str>,
    secret: &mut Option<Vec<u8>>,
) -> Result<()> {
    let need = || value.ok_or_else(|| anyhow!("{name} needs a value"));
    let flag = || -> Result<bool> {
        Ok(match value {
            None => true,
            Some(v) => matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        })
    };
    let c = &mut settings.config;
    match name {
        "listening-ip" | "L" => settings
            .listening_ips
            .push(need()?.parse().context(name.to_owned())?),
        "listening-port" | "p" => {
            settings.listening_port = need()?.parse().context("listening-port")?
        }
        "relay-ip" | "E" => settings
            .relay_ips
            .push(need()?.parse().context("relay-ip")?),
        "external-ip" | "X" => {
            let v = need()?;
            let (public, private) = match v.split_once('/') {
                Some((public, private)) => (public, Some(private.parse().context("external-ip")?)),
                None => (v, None),
            };
            settings
                .external_ips
                .push((public.parse().context("external-ip")?, private));
        }
        "min-port" => settings.min_port = need()?.parse().context("min-port")?,
        "max-port" => settings.max_port = need()?.parse().context("max-port")?,
        "no-udp" => settings.udp = !flag()?,
        "no-tcp" => settings.tcp = !flag()?,
        "realm" | "r" => c.realm = need()?.to_owned(),
        "user" | "u" => {
            let v = need()?;
            let (user, secret) = v
                .split_once(':')
                .ok_or_else(|| anyhow!("user takes name:password or name:0x<key>"))?;
            c.credentials = match secret.strip_prefix("0x") {
                Some(hex) => {
                    let key = decode_hex(hex)
                        .ok_or_else(|| anyhow!("user {user}: the key is not hex"))?;
                    std::mem::take(&mut c.credentials).with_user_key(user, key)
                }
                None => std::mem::take(&mut c.credentials).with_user(user, secret),
            };
        }
        // Read by `settings`, which needs every option first.
        "use-auth-secret" => {}
        "static-auth-secret" => *secret = Some(need()?.as_bytes().to_vec()),
        "static-auth-secret-file" => {
            let path = need()?;
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("static-auth-secret-file {path}"))?;
            let text = text.trim();
            if text.is_empty() {
                bail!("static-auth-secret-file {path} is empty");
            }
            *secret = Some(text.as_bytes().to_vec());
        }
        "rest-api-separator" => {
            let v = need()?;
            let mut chars = v.chars();
            let (Some(sep), None) = (chars.next(), chars.next()) else {
                bail!("rest-api-separator is one character");
            };
            c.credentials = std::mem::take(&mut c.credentials).with_rest_separator(sep);
        }
        "user-quota" => c.user_quota = need()?.parse().context("user-quota")?,
        "total-quota" => c.total_quota = need()?.parse().context("total-quota")?,
        "max-bps" => c.max_bps = need()?.parse().context("max-bps")?,
        "max-allocate-lifetime" => c.max_lifetime = secs(need()?)?,
        "channel-lifetime" => c.channel_lifetime = secs(need()?)?,
        "permission-lifetime" => c.permission_lifetime = secs(need()?)?,
        "stale-nonce" => c.nonce_lifetime = secs(value.unwrap_or("600"))?,
        "max-permissions" => c.max_permissions = need()?.parse().context("max-permissions")?,
        "denied-peer-ip" => {
            for range in parse_ranges(need()?)? {
                c.peer_policy = std::mem::take(&mut c.peer_policy).deny(range);
            }
        }
        "allowed-peer-ip" => {
            for range in parse_ranges(need()?)? {
                c.peer_policy = std::mem::take(&mut c.peer_policy).allow(range);
            }
        }
        "allow-loopback-peers" => {
            if flag()? {
                for range in ["127.0.0.0/8", "::1"] {
                    c.peer_policy = std::mem::take(&mut c.peer_policy)
                        .allow(range.parse().map_err(|e| anyhow!("{e}"))?);
                }
            }
        }
        "no-software-attribute" => {
            if flag()? {
                c.software = None;
            }
        }
        "software" => c.software = Some(need()?.to_owned()),
        "max-connections" => {
            settings.max_connections = need()?.parse().context("max-connections")?
        }
        "idle-timeout" => settings.idle_timeout = secs(need()?)?,
        "metrics-interval" => settings.metrics_interval = secs(need()?)?,
        // What this server always does, or never does: accepted so a coturn file loads.
        "lt-cred-mech"
        | "fingerprint"
        | "no-multicast-peers"
        | "no-loopback-peers"
        | "no-tcp-relay"
        | "no-cli"
        | "no-tls"
        | "no-dtls"
        | "no-rfc5780"
        | "no-stun-backward-compatibility"
        | "response-origin-only-with-rfc5780"
        | "verbose"
        | "v"
        | "Verbose"
        | "V"
        | "simple-log"
        | "log-file"
        | "syslog"
        | "pidfile"
        | "proc-user"
        | "proc-group"
        | "no-stdout-log"
        | "new-log-timestamp" => {}
        other => warn!("{other}: not supported by this server; ignored"),
    }
    Ok(())
}

fn secs(v: &str) -> Result<Duration> {
    Ok(Duration::from_secs(
        v.trim().parse().with_context(|| format!("{v:?} seconds"))?,
    ))
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// A CIDR range, a single address, or coturn's `first-last`, as the CIDR blocks that cover it.
fn parse_ranges(v: &str) -> Result<Vec<IpRange>> {
    let Some((first, last)) = v.split_once('-') else {
        return Ok(vec![v.parse().map_err(|e| anyhow!("{v}: {e}"))?]);
    };
    let first: IpAddr = first.trim().parse().with_context(|| v.to_owned())?;
    let last: IpAddr = last.trim().parse().with_context(|| v.to_owned())?;
    let (lo, hi, bits) = match (first, last) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            (u128::from(u32::from(a)), u128::from(u32::from(b)), 32u32)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a), u128::from(b), 128u32),
        _ => bail!("{v}: the two ends are of different families"),
    };
    if lo > hi {
        bail!("{v}: the first address is above the last");
    }
    let to_ip = |n: u128| -> IpAddr {
        if bits == 32 {
            IpAddr::V4(Ipv4Addr::from(n as u32))
        } else {
            IpAddr::V6(Ipv6Addr::from(n))
        }
    };
    // The last address of the block of 2^size addresses from `start` (aligned to it).
    let block_end = |start: u128, size: u32| {
        if size >= 128 {
            u128::MAX
        } else {
            start + ((1u128 << size) - 1)
        }
    };
    let mut out = vec![];
    let mut start = lo;
    loop {
        // The largest aligned block from `start` that stays within `hi`.
        let mut size = if start == 0 {
            bits
        } else {
            start.trailing_zeros().min(bits)
        };
        while size > 0 && block_end(start, size) > hi {
            size -= 1;
        }
        let prefix = u8::try_from(bits - size).expect("a prefix fits a byte");
        out.push(IpRange::new(to_ip(start), prefix).map_err(|e| anyhow!("{e}"))?);
        let end = block_end(start, size);
        if end >= hi {
            break;
        }
        start = end + 1;
    }
    Ok(out)
}

fn usage() -> ! {
    eprintln!(
        "usage: turn-server [--config FILE] [--NAME[=VALUE] | --NAME VALUE]...\n\
         options are coturn's names; see examples/turn-server/README.md"
    );
    std::process::exit(2);
}

/// Reads `--config FILE` and the command line (the command line wins, being read last).
fn settings() -> Result<Settings> {
    let mut settings = Settings {
        listening_ips: vec![],
        listening_port: turn::proto::DEFAULT_PORT,
        udp: true,
        tcp: true,
        relay_ips: vec![],
        external_ips: vec![],
        min_port: 49152,
        max_port: 65535,
        max_connections: 4096,
        idle_timeout: Duration::from_secs(600),
        metrics_interval: Duration::from_secs(60),
        config: ServerConfig::default(),
    };
    let mut secret: Option<Vec<u8>> = None;
    let mut use_auth_secret = false;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cli: Vec<(String, Option<String>)> = vec![];
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let Some(body) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            usage();
        };
        if body == "help" || body == "h" {
            usage();
        }
        let (name, value) = match body.split_once('=') {
            Some((n, v)) => (n.to_owned(), Some(v.to_owned())),
            None => {
                let next = args.get(i + 1).filter(|n| !n.starts_with('-'));
                match next {
                    Some(v) if !is_flag(body) => {
                        i += 1;
                        (body.to_owned(), Some(v.clone()))
                    }
                    _ => (body.to_owned(), None),
                }
            }
        };
        cli.push((name, value));
        i += 1;
    }

    let mut options: Vec<(String, Option<String>)> = vec![];
    if let Some((_, Some(path))) = cli.iter().find(|(n, _)| n == "config" || n == "c") {
        let text = std::fs::read_to_string(path).with_context(|| format!("--config {path}"))?;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("--").unwrap_or(line);
            options.push(match line.split_once('=') {
                Some((n, v)) => (
                    n.trim().to_owned(),
                    Some(v.trim().trim_matches('"').to_owned()),
                ),
                None => (line.to_owned(), None),
            });
        }
    }
    options.extend(cli.into_iter().filter(|(n, _)| n != "config" && n != "c"));
    if let Ok(env_secret) = std::env::var(SECRET_ENV)
        && !env_secret.is_empty()
    {
        secret = Some(env_secret.into_bytes());
    }
    for (name, value) in &options {
        if name == "use-auth-secret" {
            use_auth_secret = !matches!(value.as_deref(), Some("0" | "false" | "no" | "off"));
        }
        apply(&mut settings, name, value.as_deref(), &mut secret)?;
    }
    if use_auth_secret {
        let secret = secret.ok_or_else(|| {
            anyhow!(
                "use-auth-secret needs static-auth-secret-file, {SECRET_ENV} or static-auth-secret"
            )
        })?;
        let c = &mut settings.config;
        c.credentials = std::mem::take(&mut c.credentials).with_rest_secret(secret);
    } else if secret.is_some() {
        warn!(
            "a static auth secret is set but use-auth-secret is not: REST credentials are refused"
        );
    }
    if settings.config.credentials.user_count() == 0
        && !settings.config.credentials.has_rest_secret()
    {
        bail!("no credentials: give user=name:password, or use-auth-secret with a secret");
    }
    if !settings.udp && !settings.tcp {
        bail!("no-udp and no-tcp leave no listener");
    }
    if settings.min_port == 0 || settings.min_port > settings.max_port {
        bail!("min-port..max-port is not a port range");
    }
    if settings.listening_ips.is_empty() {
        settings
            .listening_ips
            .push(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }
    Ok(settings)
}

/// Options that take no value, so a following argument is not read as theirs.
fn is_flag(name: &str) -> bool {
    matches!(
        name,
        "use-auth-secret"
            | "no-udp"
            | "no-tcp"
            | "lt-cred-mech"
            | "fingerprint"
            | "no-multicast-peers"
            | "no-loopback-peers"
            | "allow-loopback-peers"
            | "no-tcp-relay"
            | "no-software-attribute"
            | "no-cli"
            | "no-tls"
            | "no-dtls"
            | "verbose"
            | "v"
    )
}

/// What the socket tasks hand the core.
enum Input {
    Client(FiveTuple, Vec<u8>),
    Peer(RelayId, SocketAddr, Vec<u8>),
    TcpOpened(FiveTuple, mpsc::Sender<Vec<u8>>),
    TcpClosed(FiveTuple),
}

/// The relay addresses per family: the address to bind and the one to hand out.
#[derive(Debug, Clone, Copy)]
struct RelayAddress {
    bind: IpAddr,
    advertised: IpAddr,
}

struct Relays {
    v4: Option<RelayAddress>,
    v6: Option<RelayAddress>,
    min_port: u16,
    max_port: u16,
    next_port: u16,
    sockets: HashMap<RelayId, (Arc<UdpSocket>, JoinHandle<()>)>,
}

impl Relays {
    /// Binds a relay socket of `family` on a free port of the range.
    fn open(&mut self, family: AddressFamily) -> Result<(Arc<UdpSocket>, SocketAddr)> {
        let address = match family {
            AddressFamily::Ipv4 => self.v4,
            AddressFamily::Ipv6 => self.v6,
        }
        .ok_or_else(|| anyhow!("no relay address of this family"))?;
        let span = u32::from(self.max_port - self.min_port) + 1;
        for _ in 0..span.min(256) {
            let port = self.next_port;
            self.next_port = if self.next_port >= self.max_port {
                self.min_port
            } else {
                self.next_port + 1
            };
            let addr = SocketAddr::new(address.bind, port);
            let Ok(socket) = bind(addr, Type::DGRAM, Protocol::UDP) else {
                continue;
            };
            let socket = UdpSocket::from_std(socket.into())?;
            return Ok((Arc::new(socket), SocketAddr::new(address.advertised, port)));
        }
        bail!("no free relay port")
    }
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

async fn serve_udp(socket: Arc<UdpSocket>, inputs: mpsc::Sender<Input>) {
    let local = match socket.local_addr() {
        Ok(local) => local,
        Err(e) => return warn!("udp listener: {e}"),
    };
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            Err(e) => {
                debug!("udp receive: {e}");
                continue;
            }
        };
        let tuple = FiveTuple {
            client: from,
            server: local,
            protocol: TransportProtocol::UDP,
        };
        // Full: the core is behind; drop, as the network would.
        let _ = inputs.try_send(Input::Client(tuple, buf[..n].to_vec()));
    }
}

async fn serve_relay(socket: Arc<UdpSocket>, relay: RelayId, inputs: mpsc::Sender<Input>) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        match socket.recv_from(&mut buf).await {
            Ok((n, from)) => {
                let _ = inputs.try_send(Input::Peer(relay, from, buf[..n].to_vec()));
            }
            Err(e) => debug!("relay {relay:?} receive: {e}"),
        }
    }
}

/// TURN over TCP: STUN and (padded) ChannelData messages back to back (RFC 8656 section
/// 12.5). Closed on anything else, and after `idle` without a whole message.
async fn serve_connection(
    stream: TcpStream,
    tuple: FiveTuple,
    inputs: mpsc::Sender<Input>,
    idle: Duration,
) {
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
    if inputs.send(Input::TcpOpened(tuple, tx)).await.is_err() {
        return;
    }
    let write = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if writer.write_all(&message).await.is_err() {
                break;
            }
        }
    });
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = vec![0u8; 16 * 1024];
    'read: loop {
        loop {
            match stream_frame_len(&buf, MAX_STREAM_FRAME) {
                Ok(Some(len)) if buf.len() >= len => {
                    let message: Vec<u8> = buf.drain(..len).collect();
                    if inputs.send(Input::Client(tuple, message)).await.is_err() {
                        break 'read;
                    }
                }
                Ok(_) => break,
                Err(e) => {
                    debug!("tcp {}: {e}; closing", tuple.client);
                    break 'read;
                }
            }
        }
        match tokio::time::timeout(idle, reader.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => {
                debug!("tcp {}: idle; closing", tuple.client);
                break;
            }
        }
    }
    let _ = inputs.send(Input::TcpClosed(tuple)).await;
    write.abort();
}

async fn serve_tcp(
    listener: TcpListener,
    inputs: mpsc::Sender<Input>,
    connections: Arc<Semaphore>,
    idle: Duration,
) {
    let local = match listener.local_addr() {
        Ok(local) => local,
        Err(e) => return warn!("tcp listener: {e}"),
    };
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
        let _ = stream.set_nodelay(true);
        let tuple = FiveTuple {
            client: from,
            server: local,
            protocol: TransportProtocol::TCP,
        };
        let inputs = inputs.clone();
        tokio::spawn(async move {
            serve_connection(stream, tuple, inputs, idle).await;
            drop(permit);
        });
    }
}

/// The core task: the only owner of the server.
struct Core {
    server: Server,
    listeners: HashMap<SocketAddr, Arc<UdpSocket>>,
    connections: HashMap<FiveTuple, mpsc::Sender<Vec<u8>>>,
    relays: Relays,
    inputs: mpsc::Sender<Input>,
}

impl Core {
    fn dispatch(&mut self, now: Instant) {
        while let Some(output) = self.server.poll_output() {
            match output {
                Output::ToClient { tuple, data } => match tuple.protocol {
                    TransportProtocol::TCP => {
                        if let Some(conn) = self.connections.get(&tuple) {
                            let _ = conn.try_send(data);
                        }
                    }
                    _ => {
                        if let Some(socket) = self.listeners.get(&tuple.server) {
                            let _ = socket.try_send_to(&data, tuple.client);
                        }
                    }
                },
                Output::ToPeer { relay, peer, data } => {
                    if let Some((socket, _)) = self.relays.sockets.get(&relay) {
                        let _ = socket.try_send_to(&data, peer);
                    }
                }
                Output::OpenRelay {
                    relay,
                    family,
                    tuple,
                } => match self.relays.open(family) {
                    Ok((socket, advertised)) => {
                        let task =
                            tokio::spawn(serve_relay(socket.clone(), relay, self.inputs.clone()));
                        self.relays.sockets.insert(relay, (socket, task));
                        self.server.relay_opened(now, relay, Some(advertised));
                        debug!("relay {relay:?} for {tuple} at {advertised}");
                    }
                    Err(e) => {
                        warn!("relay for {tuple}: {e}");
                        self.server.relay_opened(now, relay, None);
                    }
                },
                Output::CloseRelay { relay } => {
                    if let Some((_, task)) = self.relays.sockets.remove(&relay) {
                        task.abort();
                    }
                }
                Output::Event(event) => match event {
                    ServerEvent::AllocationCreated {
                        tuple,
                        relayed,
                        username,
                        ..
                    } => info!("allocation {tuple} at {relayed} for {username:?}"),
                    ServerEvent::AllocationDeleted { tuple, reason, .. } => {
                        info!("allocation {tuple} ended: {reason:?}")
                    }
                    ServerEvent::PeerDenied { tuple, peer } => {
                        info!("{tuple}: peer {peer} denied")
                    }
                    ServerEvent::QuotaReached { tuple, username } => {
                        info!("{tuple}: quota reached for {username:?}")
                    }
                    other => debug!("{other:?}"),
                },
                _ => {}
            }
        }
    }

    fn log_metrics(&self) {
        let m = self.server.metrics();
        info!(
            "allocations {} (created {}, ended {}); relayed to peers {} packets / {} bytes, \
             to clients {} / {}; 401 {} challenges, {} failures; 438 {}; 403 {}; 486 {}; \
             dropped: bandwidth {}, permission {}, loop {}, malformed {}; bindings {}",
            self.server.allocation_count(),
            m.allocations_created,
            m.allocations_deleted,
            m.packets_to_peers,
            m.bytes_to_peers,
            m.packets_to_clients,
            m.bytes_to_clients,
            m.challenges,
            m.auth_failures,
            m.stale_nonces,
            m.peers_denied,
            m.quota_refusals,
            m.bandwidth_drops,
            m.permission_drops,
            m.loop_drops,
            m.malformed,
            m.bindings,
        );
    }
}

/// The relay address of `family`: the first relay-ip of the family, or else the first
/// listening ip of the family that is not unspecified; handed out as its external-ip mapping.
fn relay_address(settings: &Settings, v4: bool) -> Option<RelayAddress> {
    let family = |ip: &IpAddr| ip.is_ipv4() == v4;
    let bind = settings
        .relay_ips
        .iter()
        .copied()
        .find(family)
        .or_else(|| {
            settings
                .listening_ips
                .iter()
                .copied()
                .find(|ip| family(ip) && !ip.is_unspecified())
        })?;
    let advertised = settings
        .external_ips
        .iter()
        .find(|(public, private)| match private {
            Some(private) => *private == bind,
            None => family(public),
        })
        .map_or(bind, |(public, _)| *public);
    Some(RelayAddress { bind, advertised })
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut settings = settings()?;

    let v4 = relay_address(&settings, true);
    let v6 = relay_address(&settings, false);
    if v4.is_none() && v6.is_none() {
        bail!("no relay address: give relay-ip (or a listening-ip that is not 0.0.0.0 / ::)");
    }
    settings.config.relay_ipv4 = v4.is_some();
    settings.config.relay_ipv6 = v6.is_some();
    for relay in [v4, v6].into_iter().flatten() {
        info!(
            "relaying from {} (handed out as {})",
            relay.bind, relay.advertised
        );
    }

    let (inputs, mut rx) = mpsc::channel::<Input>(8192);
    let mut tasks = tokio::task::JoinSet::new();
    let mut listeners = HashMap::new();
    let mut own = vec![];
    let connections = Arc::new(Semaphore::new(settings.max_connections));
    for ip in &settings.listening_ips {
        let addr = SocketAddr::new(*ip, settings.listening_port);
        own.push(addr);
        if settings.udp {
            let socket =
                bind(addr, Type::DGRAM, Protocol::UDP).with_context(|| format!("udp {addr}"))?;
            let socket = Arc::new(UdpSocket::from_std(socket.into())?);
            info!("TURN over UDP on {}", socket.local_addr()?);
            listeners.insert(socket.local_addr()?, socket.clone());
            tasks.spawn(serve_udp(socket, inputs.clone()));
        }
        if settings.tcp {
            let socket =
                bind(addr, Type::STREAM, Protocol::TCP).with_context(|| format!("tcp {addr}"))?;
            socket.listen(1024)?;
            let listener = TcpListener::from_std(socket.into())?;
            info!("TURN over TCP on {}", listener.local_addr()?);
            tasks.spawn(serve_tcp(
                listener,
                inputs.clone(),
                connections.clone(),
                settings.idle_timeout,
            ));
        }
    }
    // Loop prevention: the listening port on every address the server is known by.
    for ip in settings
        .relay_ips
        .iter()
        .chain(settings.external_ips.iter().map(|(public, _)| public))
    {
        own.push(SocketAddr::new(*ip, settings.listening_port));
    }
    settings.config.own_addresses = own;

    let provider = turn::crypto::default_provider().map_err(|e| anyhow!("crypto provider: {e}"))?;
    let server = Server::new(
        settings.config.clone(),
        provider,
        Instant::now(),
        SystemTime::now(),
    )
    .map_err(|e| anyhow!("{e}"))?;
    info!(
        "realm {:?}; {} users{}; quotas: user {}, total {}; max-bps {}",
        settings.config.realm,
        settings.config.credentials.user_count(),
        if settings.config.credentials.has_rest_secret() {
            ", REST secret set"
        } else {
            ""
        },
        settings.config.user_quota,
        settings.config.total_quota,
        settings.config.max_bps,
    );
    let mut core = Core {
        server,
        listeners,
        connections: HashMap::new(),
        relays: Relays {
            v4,
            v6,
            min_port: settings.min_port,
            max_port: settings.max_port,
            next_port: settings.min_port,
            sockets: HashMap::new(),
        },
        inputs,
    };

    let mut metrics = tokio::time::interval(settings.metrics_interval);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            input = rx.recv() => {
                let Some(input) = input else { break };
                let now = Instant::now();
                match input {
                    Input::Client(tuple, data) => core.server.handle_client(now, tuple, &data),
                    Input::Peer(relay, peer, data) => core.server.handle_peer(now, relay, peer, &data),
                    Input::TcpOpened(tuple, sender) => {
                        core.connections.insert(tuple, sender);
                    }
                    Input::TcpClosed(tuple) => {
                        core.connections.remove(&tuple);
                        core.server.client_closed(tuple);
                    }
                }
                core.dispatch(now);
            }
            _ = tick.tick() => {
                let now = Instant::now();
                core.server.set_unix_time(now, SystemTime::now());
                if core.server.poll_timeout().is_some_and(|at| at <= now) {
                    core.server.handle_timeout(now);
                }
                core.dispatch(now);
            }
            _ = metrics.tick() => core.log_metrics(),
            _ = tokio::signal::ctrl_c() => {
                info!("stopping");
                break;
            }
            _ = tasks.join_next() => {
                warn!("a listener stopped");
                break;
            }
        }
    }
    core.log_metrics();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coturn_ranges_become_cidr_blocks() {
        let blocks = |v: &str| -> Vec<String> {
            parse_ranges(v)
                .unwrap()
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(blocks("10.0.0.0-10.255.255.255"), ["10.0.0.0/8"]);
        assert_eq!(blocks("0.0.0.0-0.255.255.255"), ["0.0.0.0/8"]);
        assert_eq!(blocks("192.168.1.1"), ["192.168.1.1/32"]);
        assert_eq!(blocks("172.16.0.0/12"), ["172.16.0.0/12"]);
        assert_eq!(
            blocks("10.0.0.1-10.0.0.6"),
            ["10.0.0.1/32", "10.0.0.2/31", "10.0.0.4/31", "10.0.0.6/32"]
        );
        assert_eq!(blocks("0.0.0.0-255.255.255.255"), ["0.0.0.0/0"]);
        assert_eq!(
            blocks("::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
            ["::/0"]
        );
        assert_eq!(
            blocks("fc00::-fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
            ["fc00::/7"]
        );
        assert_eq!(
            blocks("::ffff:0.0.0.0-::ffff:255.255.255.255"),
            ["::ffff:0.0.0.0/96"]
        );
        assert!(parse_ranges("10.0.0.2-10.0.0.1").is_err());
        assert!(parse_ranges("10.0.0.1-::1").is_err());
    }

    #[test]
    fn hex_keys_decode() {
        assert_eq!(
            decode_hex("bc807ee29df3c9ffa736523fb2c4e8ee").map(|k| k.len()),
            Some(16)
        );
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("zz"), None);
    }
}
