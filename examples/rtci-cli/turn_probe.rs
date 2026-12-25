//! `rtci-cli turn-test`: live STUN Binding or authenticated TURN Allocate → Refresh (including
//! optional RFC 8016 `MOBILITY-TICKET` check) → `Refresh(LIFETIME=0)` teardown over UDP or TCP.

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, ValueEnum};
use rtci::crypto::RTCCrypto;
use rtci::stun::attributes::ATTR_SOFTWARE;
use rtci::stun::error_code::{CODE_UNKNOWN_ATTRIBUTE, ErrorCodeAttribute};
use rtci::stun::fingerprint::FINGERPRINT;
use rtci::stun::long_term::{LongTermCredentials, LongTermResponse};
use rtci::stun::message::{
    BINDING_REQUEST, BINDING_SUCCESS, CLASS_ERROR_RESPONSE, CLASS_SUCCESS_RESPONSE, Getter,
    Message, Setter, TransactionId,
};
use rtci::stun::textattrs::TextAttribute;
use rtci::stun::validated::Validator;
use rtci::stun::xoraddr::XorMappedAddress;
use rtci::turn::proto::lifetime::Lifetime;
use rtci::turn::proto::reqtrans::RequestedTransport;
use rtci::turn::proto::{
    CODE_MOBILITY_FORBIDDEN, MobilityTicket, PROTO_UDP, allocate_request, refresh_request,
};
use rtci::turn::rest::rest_password;
use rtci::turn::server::{MAX_STREAM_FRAME, stream_frame_len};
use serde::Serialize;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_TIMEOUT_MS: u64 = 3000;
const REFRESH_LIFETIME_SECS: u64 = 600;
const REST_CREDENTIAL_TTL_SECS: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TurnTransport {
    Udp,
    Tcp,
}

#[derive(Debug, Args)]
pub(crate) struct TurnTestArgs {
    /// Target STUN/TURN server (`host:port`).
    pub(crate) server: String,

    /// Transport protocol (`udp` or `tcp`).
    #[arg(long, value_enum, default_value_t = TurnTransport::Udp)]
    pub(crate) transport: TurnTransport,

    /// Long-term TURN username (requires `--pass`).
    #[arg(long)]
    pub(crate) user: Option<String>,

    /// Long-term TURN password (requires `--user`).
    #[arg(long)]
    pub(crate) pass: Option<String>,

    /// TURN REST API shared secret (`static-auth-secret`) to derive ephemeral credentials.
    #[arg(long)]
    pub(crate) secret: Option<String>,

    /// Request and verify RFC 8016 `MOBILITY-TICKET` issuance and rotation on `Refresh`.
    #[arg(long)]
    pub(crate) mobility: bool,

    /// Per-transaction timeout in milliseconds.
    #[arg(long = "timeout-ms", default_value_t = DEFAULT_TIMEOUT_MS)]
    pub(crate) timeout_ms: u64,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TurnTestReport {
    pub(crate) mode: String,
    pub(crate) server: String,
    pub(crate) resolved_addr: String,
    pub(crate) transport: TurnTransport,
    pub(crate) handshake_rtt_ms: f64,
    pub(crate) mapped_addr: Option<String>,
    pub(crate) relayed_addr: Option<String>,
    pub(crate) granted_lifetime_secs: Option<u64>,
    pub(crate) refresh_rtt_ms: Option<f64>,
    pub(crate) teardown_ok: Option<bool>,
    pub(crate) software: Option<String>,
    pub(crate) realm: Option<String>,
    pub(crate) mobility_requested: bool,
    pub(crate) mobility_supported: Option<bool>,
    pub(crate) mobility_ticket_rotated: Option<bool>,
    pub(crate) mobility_detail: Option<String>,
}

enum TransportConn {
    Udp {
        socket: UdpSocket,
        peer: SocketAddr,
    },
    Tcp {
        stream: TcpStream,
        read_buf: Vec<u8>,
    },
}

impl TransportConn {
    fn connect(transport: TurnTransport, peer: SocketAddr, timeout: Duration) -> Result<Self> {
        match transport {
            TurnTransport::Udp => {
                let bind = if peer.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                };
                let socket = UdpSocket::bind(bind).context("bind UDP socket")?;
                socket.set_read_timeout(Some(timeout))?;
                socket.set_write_timeout(Some(timeout))?;
                Ok(Self::Udp { socket, peer })
            }
            TurnTransport::Tcp => {
                let stream = TcpStream::connect_timeout(&peer, timeout)
                    .with_context(|| format!("TCP connect to {peer}"))?;
                stream.set_read_timeout(Some(timeout))?;
                stream.set_write_timeout(Some(timeout))?;
                let _ = stream.set_nodelay(true);
                Ok(Self::Tcp {
                    stream,
                    read_buf: Vec::with_capacity(2048),
                })
            }
        }
    }

    fn exchange(&mut self, request: &Message, timeout: Duration) -> Result<(Message, Duration)> {
        let started = Instant::now();
        let deadline = started + timeout;
        match self {
            Self::Udp { socket, peer } => {
                socket
                    .send_to(&request.raw, *peer)
                    .with_context(|| format!("UDP send to {peer}"))?;
                let mut buf = [0u8; 4096];
                loop {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        bail!("UDP transaction timed out after {} ms", timeout.as_millis());
                    }
                    socket.set_read_timeout(Some(rem))?;
                    let (n, _from) = socket.recv_from(&mut buf).context("UDP recv")?;
                    let mut resp = Message::new();
                    resp.raw = buf[..n].to_vec();
                    if resp.decode().is_ok() && resp.transaction_id == request.transaction_id {
                        return Ok((resp, started.elapsed()));
                    }
                }
            }
            Self::Tcp { stream, read_buf } => {
                stream
                    .write_all(&request.raw)
                    .context("TCP write STUN message")?;
                let mut tmp = [0u8; 4096];
                loop {
                    if let Some(frame_len) = stream_frame_len(read_buf, MAX_STREAM_FRAME)
                        .map_err(|e| anyhow!("invalid TCP frame: {e}"))?
                        && read_buf.len() >= frame_len
                    {
                        let frame: Vec<u8> = read_buf.drain(..frame_len).collect();
                        let mut resp = Message::new();
                        resp.raw = frame;
                        if resp.decode().is_ok() && resp.transaction_id == request.transaction_id {
                            return Ok((resp, started.elapsed()));
                        }
                        continue;
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        bail!("TCP transaction timed out after {} ms", timeout.as_millis());
                    }
                    stream.set_read_timeout(Some(rem))?;
                    let n = stream.read(&mut tmp).context("TCP read")?;
                    if n == 0 {
                        bail!("TURN server closed TCP connection unexpectedly");
                    }
                    read_buf.extend_from_slice(&tmp[..n]);
                }
            }
        }
    }
}

fn resolve_target(target: &str) -> Result<SocketAddr> {
    let mut addrs: Vec<SocketAddr> = target
        .to_socket_addrs()
        .with_context(|| format!("failed to resolve `{target}`"))?
        .collect();
    if addrs.is_empty() {
        bail!("no socket addresses resolved for `{target}`");
    }
    addrs.sort_by_key(|a| !a.is_ipv4());
    Ok(addrs[0])
}

/// Resolves optional credentials from CLI args: returns `Ok(None)` for unauthenticated STUN Binding,
/// or `Ok(Some((username, password)))` for authenticated TURN.
fn resolve_credentials(
    args: &TurnTestArgs,
    crypto: &dyn RTCCrypto,
) -> Result<Option<(String, String)>> {
    match (&args.user, &args.pass, &args.secret) {
        (None, None, None) => Ok(None),
        (Some(u), Some(p), None) => Ok(Some((u.clone(), p.clone()))),
        (None, None, Some(secret)) => {
            let expiry = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                + REST_CREDENTIAL_TTL_SECS;
            let username = format!("{expiry}:rtci-cli");
            let pw_bytes = rest_password(secret.as_bytes(), &username, crypto)
                .context("failed to derive TURN REST password")?;
            let password = String::from_utf8(pw_bytes.into_bytes())
                .context("derived REST password was not valid UTF-8")?;
            Ok(Some((username, password)))
        }
        (Some(_), None, None) | (None, Some(_), None) => {
            bail!("both `--user` and `--pass` must be specified together");
        }
        (_, _, Some(_)) => {
            bail!("use either `--user` + `--pass` or `--secret`, not both");
        }
    }
}

fn extract_error_code(msg: &Message) -> Option<ErrorCodeAttribute> {
    if msg.typ.class != CLASS_ERROR_RESPONSE {
        return None;
    }
    let mut err = ErrorCodeAttribute::default();
    err.get_from(msg).ok()?;
    Some(err)
}

fn extract_software(msg: &Message) -> Option<String> {
    TextAttribute::get_from_as(msg, ATTR_SOFTWARE)
        .ok()
        .map(|t| t.text)
}

/// Executes an authenticated TURN request, transparently handling up to two 401/438 challenges.
fn authenticated_exchange<F>(
    conn: &mut TransportConn,
    creds: &mut LongTermCredentials,
    crypto: &dyn RTCCrypto,
    timeout: Duration,
    mut build_attrs: F,
) -> Result<(Message, Duration)>
where
    F: FnMut(&mut Vec<Box<dyn Setter + '_>>),
{
    let started = Instant::now();
    let validator = Validator::new();

    for _attempt in 0..3 {
        let mut req = Message::new();
        let tid = TransactionId::new();
        {
            let mut setters: Vec<Box<dyn Setter + '_>> = vec![Box::new(tid)];
            build_attrs(&mut setters);
            setters.push(Box::new(creds.setter(crypto)));
            setters.push(Box::new(FINGERPRINT));
            req.build(&setters).context("build TURN request")?;
        }

        let (resp, _single_rtt) = conn.exchange(&req, timeout)?;
        match creds.check_response(&resp, &validator, crypto) {
            Ok(LongTermResponse::Challenge(_)) => {
                creds
                    .challenge(&req, &resp, crypto)
                    .map_err(|e| anyhow!("TURN authentication challenge failed: {e}"))?;
                continue;
            }
            Ok(LongTermResponse::Authenticated(_)) => {
                return Ok((resp, started.elapsed()));
            }
            Ok(_) => {
                return Ok((resp, started.elapsed()));
            }
            Err(rejection) => {
                // Before the first challenge, a non-401 error response (e.g. 420 Unknown Attribute)
                // is unauthenticated; surface it cleanly to the caller.
                if resp.typ.class == CLASS_ERROR_RESPONSE {
                    return Ok((resp, started.elapsed()));
                }
                bail!("TURN response failed validation: {rejection:?}");
            }
        }
    }

    bail!("TURN server repeatedly challenged credentials (401/438)");
}

/// Executes the `turn-test` probe and returns the structured report.
pub(crate) fn execute(args: &TurnTestArgs) -> Result<TurnTestReport> {
    let provider = rtci::crypto::default_provider().context("no default crypto provider")?;
    let crypto = provider.crypto();
    let timeout = Duration::from_millis(args.timeout_ms.max(100));
    let resolved = resolve_target(&args.server)?;
    let creds_opt = resolve_credentials(args, crypto)?;

    let mut conn = TransportConn::connect(args.transport, resolved, timeout)?;

    let Some((username, password)) = creds_opt else {
        // Unauthenticated STUN Binding probe.
        let mut req = Message::new();
        req.build(&[
            Box::new(TransactionId::new()),
            Box::new(BINDING_REQUEST),
            Box::new(FINGERPRINT),
        ])
        .context("build STUN Binding request")?;

        let (resp, rtt) = conn.exchange(&req, timeout)?;
        if resp.typ != BINDING_SUCCESS {
            let detail = extract_error_code(&resp)
                .map(|e| format!("{} {}", e.code.0, String::from_utf8_lossy(&e.reason)))
                .unwrap_or_else(|| format!("{:?}", resp.typ));
            bail!("STUN Binding failed: {detail}");
        }
        let mut xor_mapped = XorMappedAddress::default();
        let mapped = xor_mapped
            .get_from(&resp)
            .ok()
            .map(|()| SocketAddr::new(xor_mapped.ip, xor_mapped.port).to_string());
        let software = extract_software(&resp);

        return Ok(TurnTestReport {
            mode: "stun-binding".to_owned(),
            server: args.server.clone(),
            resolved_addr: resolved.to_string(),
            transport: args.transport,
            handshake_rtt_ms: rtt.as_secs_f64() * 1000.0,
            mapped_addr: mapped,
            relayed_addr: None,
            granted_lifetime_secs: None,
            refresh_rtt_ms: None,
            teardown_ok: None,
            software,
            realm: None,
            mobility_requested: false,
            mobility_supported: None,
            mobility_ticket_rotated: None,
            mobility_detail: None,
        });
    };

    let mut creds = LongTermCredentials::new(&username, &password)
        .map_err(|e| anyhow!("invalid TURN credentials: {e}"))?;

    // 1. Allocate (optionally requesting RFC 8016 MOBILITY-TICKET).
    let mut mobility_supported: Option<bool> = None;
    let mut mobility_ticket_rotated: Option<bool> = None;
    let mut mobility_detail: Option<String> = None;
    let mut active_ticket: Option<Vec<u8>> = None;

    let (alloc_resp, alloc_rtt) =
        authenticated_exchange(&mut conn, &mut creds, crypto, timeout, |attrs| {
            attrs.push(Box::new(allocate_request()));
            attrs.push(Box::new(RequestedTransport {
                protocol: PROTO_UDP,
            }));
            if args.mobility {
                attrs.push(Box::new(MobilityTicket::empty()));
            }
        })?;

    let (alloc_resp, alloc_rtt) = if args.mobility && alloc_resp.typ.class == CLASS_ERROR_RESPONSE {
        let err = extract_error_code(&alloc_resp);
        let code = err.as_ref().map(|e| e.code);
        if code == Some(CODE_MOBILITY_FORBIDDEN) || code == Some(CODE_UNKNOWN_ATTRIBUTE) {
            mobility_supported = Some(false);
            mobility_detail = Some(format!(
                "server rejected MOBILITY-TICKET ({})",
                err.map(|e| format!("{} {}", e.code.0, String::from_utf8_lossy(&e.reason)))
                    .unwrap_or_else(|| "error".to_owned())
            ));
            // Fall back to a plain Allocate so we still measure relay allocation & teardown.
            authenticated_exchange(&mut conn, &mut creds, crypto, timeout, |attrs| {
                attrs.push(Box::new(allocate_request()));
                attrs.push(Box::new(RequestedTransport {
                    protocol: PROTO_UDP,
                }));
            })?
        } else {
            let reason = err
                .map(|e| format!("{} {}", e.code.0, String::from_utf8_lossy(&e.reason)))
                .unwrap_or_else(|| format!("{:?}", alloc_resp.typ));
            bail!("TURN Allocate failed: {reason}");
        }
    } else {
        (alloc_resp, alloc_rtt)
    };

    if alloc_resp.typ.class != CLASS_SUCCESS_RESPONSE {
        let reason = extract_error_code(&alloc_resp)
            .map(|e| format!("{} {}", e.code.0, String::from_utf8_lossy(&e.reason)))
            .unwrap_or_else(|| format!("{:?}", alloc_resp.typ));
        bail!("TURN Allocate failed: {reason}");
    }

    let mut relayed = rtci::turn::proto::relayaddr::RelayedAddress::default();
    relayed
        .get_from(&alloc_resp)
        .context("Allocate response missing XOR-RELAYED-ADDRESS")?;
    let relayed_addr = SocketAddr::new(relayed.ip, relayed.port);

    let mut xor_mapped = XorMappedAddress::default();
    let mapped_addr = xor_mapped
        .get_from(&alloc_resp)
        .ok()
        .map(|()| SocketAddr::new(xor_mapped.ip, xor_mapped.port).to_string());

    let mut lifetime = Lifetime::default();
    let granted_lifetime_secs = lifetime
        .get_from(&alloc_resp)
        .ok()
        .map(|()| lifetime.0.as_secs());
    let software = extract_software(&alloc_resp);

    if args.mobility && mobility_supported.is_none() {
        let mut ticket = MobilityTicket::default();
        if ticket.get_from(&alloc_resp).is_ok() && !ticket.is_empty() {
            mobility_supported = Some(true);
            active_ticket = Some(ticket.0);
        } else {
            mobility_supported = Some(false);
            mobility_detail =
                Some("server omitted MOBILITY-TICKET in Allocate response".to_owned());
        }
    }

    // 2. Refresh (echoing & checking rotation of RFC 8016 MOBILITY-TICKET when issued).
    let ticket_for_refresh = active_ticket.clone();
    let (refresh_resp, refresh_rtt) =
        authenticated_exchange(&mut conn, &mut creds, crypto, timeout, |attrs| {
            attrs.push(Box::new(refresh_request()));
            attrs.push(Box::new(Lifetime(Duration::from_secs(
                REFRESH_LIFETIME_SECS,
            ))));
            if let Some(ref ticket_bytes) = ticket_for_refresh {
                attrs.push(Box::new(MobilityTicket::new(ticket_bytes.clone())));
            }
        })?;

    if refresh_resp.typ.class != CLASS_SUCCESS_RESPONSE {
        let reason = extract_error_code(&refresh_resp)
            .map(|e| format!("{} {}", e.code.0, String::from_utf8_lossy(&e.reason)))
            .unwrap_or_else(|| format!("{:?}", refresh_resp.typ));
        bail!("TURN Refresh failed: {reason}");
    }

    if let Some(old_ticket) = active_ticket {
        let mut rotated = MobilityTicket::default();
        if rotated.get_from(&refresh_resp).is_ok() && !rotated.is_empty() {
            let did_rotate = rotated.0 != old_ticket;
            mobility_ticket_rotated = Some(did_rotate);
            mobility_detail = Some(format!(
                "supported (ticket {} B, rotated={did_rotate})",
                rotated.0.len()
            ));
        } else {
            mobility_ticket_rotated = Some(false);
            mobility_detail =
                Some("issued on Allocate, but Refresh response omitted rotated ticket".to_owned());
        }
    }

    // 3. Teardown: Refresh(LIFETIME=0).
    let (teardown_resp, _teardown_rtt) =
        authenticated_exchange(&mut conn, &mut creds, crypto, timeout, |attrs| {
            attrs.push(Box::new(refresh_request()));
            attrs.push(Box::new(Lifetime(Duration::ZERO)));
        })?;
    let teardown_ok = teardown_resp.typ.class == CLASS_SUCCESS_RESPONSE;

    Ok(TurnTestReport {
        mode: "turn-allocate".to_owned(),
        server: args.server.clone(),
        resolved_addr: resolved.to_string(),
        transport: args.transport,
        handshake_rtt_ms: alloc_rtt.as_secs_f64() * 1000.0,
        mapped_addr,
        relayed_addr: Some(relayed_addr.to_string()),
        granted_lifetime_secs,
        refresh_rtt_ms: Some(refresh_rtt.as_secs_f64() * 1000.0),
        teardown_ok: Some(teardown_ok),
        software,
        realm: creds.realm().map(str::to_owned),
        mobility_requested: args.mobility,
        mobility_supported,
        mobility_ticket_rotated,
        mobility_detail,
    })
}

pub(crate) fn run(args: TurnTestArgs) -> Result<()> {
    let report = execute(&args)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human_report(&report);
    }
    Ok(())
}

fn print_human_report(r: &TurnTestReport) {
    println!("rtci turn-test ({})", r.mode);
    println!("============================");
    println!(
        "Server:           {} ({}, {:?})",
        r.server, r.resolved_addr, r.transport
    );
    println!("Handshake RTT:    {:.2} ms", r.handshake_rtt_ms);
    if let Some(sw) = &r.software {
        println!("Software:         {sw}");
    }
    if let Some(realm) = &r.realm {
        println!("Realm:            {realm}");
    }
    if let Some(mapped) = &r.mapped_addr {
        println!("Mapped address:   {mapped}");
    }
    if let Some(relayed) = &r.relayed_addr {
        println!("Relayed address:  {relayed}");
    }
    if let Some(lt) = r.granted_lifetime_secs {
        println!("Granted lifetime: {lt} s");
    }
    if let Some(rtt) = r.refresh_rtt_ms {
        println!("Refresh RTT:      {rtt:.2} ms");
    }
    if r.mobility_requested {
        let status = match r.mobility_supported {
            Some(true) => "supported",
            Some(false) => "not supported",
            None => "unknown",
        };
        let detail = r
            .mobility_detail
            .as_deref()
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        println!("RFC 8016 Mobility:{status}{detail}");
    }
    if let Some(ok) = r.teardown_ok {
        println!(
            "Teardown (LT=0):  {}",
            if ok {
                "OK (allocation released)"
            } else {
                "FAILED"
            }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtci::turn::server::{
        Credentials, FiveTuple, Output, Server, ServerConfig, TransportProtocol,
    };
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    /// Spins up a real in-process UDP `rtci_turn::server::Server` on `127.0.0.1:0` for testing.
    struct InProcessUdpTurn {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        final_allocations: Arc<AtomicUsize>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl InProcessUdpTurn {
        fn start(credentials: Credentials, mobility: bool) -> Self {
            let socket = UdpSocket::bind("127.0.0.1:0").expect("bind loopback UDP");
            let addr = socket.local_addr().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(25)))
                .unwrap();

            let provider = rtci::crypto::default_provider().unwrap();
            let now = Instant::now();
            let mut server = Server::new(
                ServerConfig {
                    realm: "rtci.test".to_owned(),
                    software: Some("rtci-turn-test".to_owned()),
                    credentials,
                    own_addresses: vec![addr],
                    ..Default::default()
                },
                provider,
                now,
                SystemTime::now(),
            )
            .unwrap()
            .with_mobility(mobility);

            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let final_allocations = Arc::new(AtomicUsize::new(0));
            let allocs_bg = Arc::clone(&final_allocations);

            let handle = thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let mut next_relay_port: u16 = 52_000;
                while !stop_bg.load(Ordering::Relaxed) {
                    if let Ok((n, client_addr)) = socket.recv_from(&mut buf) {
                        let t = Instant::now();
                        let tuple = FiveTuple {
                            client: client_addr,
                            server: addr,
                            protocol: TransportProtocol::UDP,
                        };
                        server.handle_client(t, tuple, &buf[..n]);
                        while let Some(output) = server.poll_output() {
                            match output {
                                Output::ToClient { tuple, data } => {
                                    let _ = socket.send_to(&data, tuple.client);
                                }
                                Output::OpenRelay { relay, .. } => {
                                    let relay_addr: SocketAddr =
                                        format!("127.0.0.1:{next_relay_port}").parse().unwrap();
                                    next_relay_port += 1;
                                    server.relay_opened(t, relay, Some(relay_addr));
                                }
                                _ => {}
                            }
                        }
                    }
                    allocs_bg.store(server.allocation_count(), Ordering::Relaxed);
                }
                allocs_bg.store(server.allocation_count(), Ordering::Relaxed);
            });

            Self {
                addr,
                stop,
                final_allocations,
                handle: Some(handle),
            }
        }

        fn shutdown(mut self) -> usize {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            self.final_allocations.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn turn_test_allocate_mobility_refresh_and_teardown_udp() {
        let srv = InProcessUdpTurn::start(Credentials::new().with_user("alice", "s3cr3t"), true);
        let args = TurnTestArgs {
            server: srv.addr.to_string(),
            transport: TurnTransport::Udp,
            user: Some("alice".to_owned()),
            pass: Some("s3cr3t".to_owned()),
            secret: None,
            mobility: true,
            timeout_ms: 2000,
            json: false,
        };

        let report = execute(&args).expect("TURN Allocate + Mobility + Teardown should succeed");
        assert_eq!(report.mode, "turn-allocate");
        assert_eq!(report.software.as_deref(), Some("rtci-turn-test"));
        assert_eq!(report.realm.as_deref(), Some("rtci.test"));
        assert!(report.relayed_addr.is_some());
        assert!(report.mapped_addr.is_some());
        assert_eq!(report.granted_lifetime_secs, Some(600));
        assert!(report.refresh_rtt_ms.is_some());
        assert_eq!(report.mobility_supported, Some(true));
        assert_eq!(report.mobility_ticket_rotated, Some(true));
        assert_eq!(report.teardown_ok, Some(true));

        let remaining = srv.shutdown();
        assert_eq!(
            remaining, 0,
            "Refresh(LIFETIME=0) must leave zero active allocations on the server"
        );
    }

    #[test]
    fn turn_test_stun_binding_without_credentials() {
        let srv = InProcessUdpTurn::start(Credentials::new(), true);
        let args = TurnTestArgs {
            server: srv.addr.to_string(),
            transport: TurnTransport::Udp,
            user: None,
            pass: None,
            secret: None,
            mobility: false,
            timeout_ms: 2000,
            json: false,
        };

        let report = execute(&args).expect("STUN Binding should succeed");
        assert_eq!(report.mode, "stun-binding");
        assert!(report.mapped_addr.is_some());
        assert!(report.relayed_addr.is_none());
        let _ = srv.shutdown();
    }

    #[test]
    fn turn_test_tcp_with_rest_secret() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback TCP");
        let addr = listener.local_addr().unwrap();
        let secret = "super-secret-rest-key";

        let provider = rtci::crypto::default_provider().unwrap();
        let mut server = Server::new(
            ServerConfig {
                realm: "rtci.tcp.test".to_owned(),
                software: Some("rtci-turn-tcp".to_owned()),
                credentials: Credentials::new().with_rest_secret(secret.as_bytes().to_vec()),
                own_addresses: vec![addr],
                ..Default::default()
            },
            provider,
            Instant::now(),
            SystemTime::now(),
        )
        .unwrap();

        let handle = thread::spawn(move || {
            let (mut stream, client_addr) = listener.accept().expect("accept client");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let tuple = FiveTuple {
                client: client_addr,
                server: addr,
                protocol: TransportProtocol::TCP,
            };
            let mut read_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        read_buf.extend_from_slice(&tmp[..n]);
                        while let Ok(Some(frame_len)) =
                            stream_frame_len(&read_buf, MAX_STREAM_FRAME)
                        {
                            if read_buf.len() < frame_len {
                                break;
                            }
                            let frame: Vec<u8> = read_buf.drain(..frame_len).collect();
                            let t = Instant::now();
                            server.handle_client(t, tuple, &frame);
                            while let Some(output) = server.poll_output() {
                                match output {
                                    Output::ToClient { data, .. } => {
                                        let _ = stream.write_all(&data);
                                    }
                                    Output::OpenRelay { relay, .. } => {
                                        server.relay_opened(
                                            t,
                                            relay,
                                            Some("127.0.0.1:53000".parse().unwrap()),
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            server.allocation_count()
        });

        let args = TurnTestArgs {
            server: addr.to_string(),
            transport: TurnTransport::Tcp,
            user: None,
            pass: None,
            secret: Some(secret.to_owned()),
            mobility: false,
            timeout_ms: 2000,
            json: false,
        };
        let report = execute(&args).expect("TCP TURN REST test should succeed");
        assert_eq!(report.mode, "turn-allocate");
        assert_eq!(report.transport, TurnTransport::Tcp);
        assert_eq!(report.software.as_deref(), Some("rtci-turn-tcp"));
        assert_eq!(report.teardown_ok, Some(true));

        let remaining = handle.join().unwrap();
        assert_eq!(remaining, 0);
    }
}
