//! Real localhost socket E2E integration tests for:
//! 1. RFC 8016 TURN Mobility (`MOBILITY-TICKET`) live UDP migration across real loopback sockets,
//!    including ticket rotation, peer-to-new-socket delivery, and `405 Mobility Forbidden`
//!    negative cases.
//! 2. Enterprise proxy traversal (`rtci_turn::client::proxy::HttpConnectProxy` and `Socks5Proxy`)
//!    over real loopback TCP and UDP sockets relaying real RFC 8489 STUN / TURN frames.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rtci_turn::client::proxy::{
    HttpConnectProxy, HttpConnectResult, HttpConnectState, Socks5Addr, Socks5Command, Socks5Proxy,
    Socks5State, Socks5Step, decode_socks5_udp_datagram, encode_socks5_udp_datagram,
};
use stun::message::{BINDING_REQUEST, BINDING_SUCCESS, Message, Setter};
use stun::xoraddr::XorMappedAddress;

fn build_stun_binding_request() -> (Message, Vec<u8>) {
    let mut msg = Message::new();
    msg.build(&[
        Box::new(BINDING_REQUEST),
        Box::new(stun::message::TransactionId::new()),
    ])
    .expect("build STUN Binding request");
    let raw = msg.raw.clone();
    (msg, raw)
}

fn build_stun_binding_response(req: &Message, mapped: SocketAddr) -> Vec<u8> {
    let mut resp = Message::new();
    let setters: Vec<Box<dyn Setter>> = vec![
        Box::new(req.transaction_id),
        Box::new(BINDING_SUCCESS),
        Box::new(XorMappedAddress {
            ip: mapped.ip(),
            port: mapped.port(),
        }),
    ];
    resp.build(&setters).expect("build STUN Binding response");
    resp.raw
}

// ============================================================================
// 1. RFC 8016 Real Localhost UDP Mobility Migration + Negative 405 Cases
// ============================================================================

#[cfg(feature = "server")]
mod mobility_udp {
    use super::*;
    use std::collections::HashMap;
    use std::io::ErrorKind;
    use std::sync::Arc;
    use std::time::{Instant, SystemTime};

    use bytes::BytesMut;
    use rtci_turn::client::{Client, ClientConfig, Event};
    use rtci_turn::crypto::RTCCryptoProvider;
    use rtci_turn::proto::mobility_ticket::{CODE_MOBILITY_FORBIDDEN, MobilityTicket};
    use rtci_turn::server::{
        Credentials, FiveTuple, Output, PeerPolicy, RelayId, Server, ServerConfig, ServerEvent,
        TransportProtocol,
    };
    use sansio::Protocol;
    use shared::{TransportContext, TransportMessage};
    use stun::error_code::ErrorCodeAttribute;
    use stun::integrity::MessageIntegrity;
    use stun::message::{CLASS_REQUEST, Getter, METHOD_REFRESH, MessageType};
    use stun::textattrs::{Nonce, Realm, Username};

    const REALM: &str = "mobility.local";
    const USER: &str = "roamer";
    const PASS: &str = "wifi-to-5g-secret";

    fn provider() -> Arc<dyn RTCCryptoProvider> {
        rtci_turn::crypto::default_provider().expect("built-in crypto provider")
    }

    fn bind_nonblocking_udp() -> (UdpSocket, SocketAddr) {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind loopback UDP");
        sock.set_nonblocking(true).expect("set nonblocking");
        let addr = sock.local_addr().expect("local addr");
        (sock, addr)
    }

    /// Reads one datagram if available, ignoring Windows `WSAECONNRESET` ICMP artifacts.
    fn try_recv(sock: &UdpSocket, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
        loop {
            match sock.recv_from(buf) {
                Ok(v) => return Some(v),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return None,
                Err(e) if e.kind() == ErrorKind::ConnectionReset => continue,
                Err(e) => panic!("unexpected UDP recv_from error: {e}"),
            }
        }
    }

    struct RealUdpServer {
        sock: UdpSocket,
        addr: SocketAddr,
        server: Server,
        relays: HashMap<RelayId, UdpSocket>,
        events: Vec<ServerEvent>,
    }

    impl RealUdpServer {
        fn new(mobility_enabled: bool) -> Self {
            let (sock, addr) = bind_nonblocking_udp();
            let now = Instant::now();
            let config = ServerConfig {
                realm: REALM.to_owned(),
                credentials: Credentials::new().with_user(USER, PASS),
                own_addresses: vec![addr],
                peer_policy: PeerPolicy::new().allow("127.0.0.0/8".parse().unwrap()),
                ..Default::default()
            };
            let server = Server::new(config, provider(), now, SystemTime::now())
                .expect("create TURN server")
                .with_mobility(mobility_enabled);
            Self {
                sock,
                addr,
                server,
                relays: HashMap::new(),
                events: Vec::new(),
            }
        }

        fn poll(&mut self) {
            let mut buf = [0u8; 4096];
            let now = Instant::now();

            // Drain inbound client packets on the real server UDP socket.
            while let Some((n, from)) = try_recv(&self.sock, &mut buf) {
                let tuple = FiveTuple {
                    client: from,
                    server: self.addr,
                    protocol: TransportProtocol::UDP,
                };
                self.server.handle_client(now, tuple, &buf[..n]);
            }

            // Drain inbound peer packets on every real relay UDP socket.
            let relay_ids: Vec<RelayId> = self.relays.keys().copied().collect();
            for rid in relay_ids {
                if let Some(rsock) = self.relays.get(&rid) {
                    while let Some((n, from)) = try_recv(rsock, &mut buf) {
                        self.server.handle_peer(now, rid, from, &buf[..n]);
                    }
                }
            }

            // Flush all server outputs onto real UDP sockets.
            while let Some(output) = self.server.poll_output() {
                match output {
                    Output::ToClient { tuple, data } => {
                        self.sock
                            .send_to(&data, tuple.client)
                            .expect("send server -> client");
                    }
                    Output::OpenRelay { relay, .. } => {
                        let (rsock, raddr) = bind_nonblocking_udp();
                        self.relays.insert(relay, rsock);
                        self.server.relay_opened(now, relay, Some(raddr));
                    }
                    Output::ToPeer { relay, peer, data }
                    | Output::ToPeerDontFragment { relay, peer, data } => {
                        if let Some(rsock) = self.relays.get(&relay) {
                            rsock.send_to(&data, peer).expect("send relay -> peer");
                        }
                    }
                    Output::CloseRelay { relay } => {
                        self.relays.remove(&relay);
                    }
                    Output::Event(ev) => self.events.push(ev),
                    _ => {}
                }
            }
        }
    }

    fn pump_client_over_socket(
        client: &mut Client,
        active_sock: &UdpSocket,
        active_addr: SocketAddr,
        server_addr: SocketAddr,
        events: &mut Vec<Event>,
    ) {
        let now = Instant::now();
        while let Some(tx) = client.poll_write() {
            assert_eq!(tx.transport.local_addr, active_addr);
            active_sock
                .send_to(&tx.message, tx.transport.peer_addr)
                .expect("send client -> server");
        }
        let mut buf = [0u8; 4096];
        while let Some((n, from)) = try_recv(active_sock, &mut buf) {
            if from == server_addr {
                client
                    .handle_read(TransportMessage {
                        now,
                        transport: TransportContext {
                            local_addr: active_addr,
                            peer_addr: from,
                            transport_protocol: TransportProtocol::UDP,
                            ecn: None,
                        },
                        message: BytesMut::from(&buf[..n]),
                    })
                    .expect("client handle_read");
            }
        }
        while let Some(ev) = client.poll_event() {
            events.push(ev);
        }
    }

    #[test]
    fn rfc8016_real_udp_live_mobility_migration_and_bidirectional_relay() {
        let mut srv = RealUdpServer::new(true);
        let (sock_a, addr_a) = bind_nonblocking_udp();
        let (sock_b, addr_b) = bind_nonblocking_udp();
        let (sock_c, addr_c) = bind_nonblocking_udp();
        let (peer_sock, peer_addr) = bind_nonblocking_udp();
        assert_ne!(addr_a.port(), addr_b.port());
        assert_ne!(addr_b.port(), addr_c.port());

        let mut client = Client::new(
            ClientConfig {
                turn_serv_addr: srv.addr.to_string(),
                local_addr: addr_a,
                transport_protocol: TransportProtocol::UDP,
                username: USER.to_owned(),
                password: PASS.to_owned(),
                ..Default::default()
            },
            provider(),
        )
        .expect("create TURN client")
        .with_mobility(true);

        let mut events = Vec::new();
        let mut peer_buf = [0u8; 4096];

        // 1. Allocate over socket A with MOBILITY-TICKET requested.
        client.allocate(Instant::now()).expect("allocate");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut relayed_addr = None;
        while Instant::now() < deadline && relayed_addr.is_none() {
            pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
            srv.poll();
            pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
            relayed_addr = events.iter().find_map(|e| match e {
                Event::AllocateResponse(_, addr) => Some(*addr),
                _ => None,
            });
            thread::sleep(Duration::from_millis(1));
        }
        let relayed = relayed_addr.expect("TURN allocation succeeded over real UDP");
        let ticket1 = client
            .mobility_ticket()
            .expect("server issued MOBILITY-TICKET")
            .to_vec();
        assert!(!ticket1.is_empty());

        // 2. Create permission for real localhost peer socket and exchange data both ways on A.
        events.clear();
        client
            .relay(relayed)
            .expect("relay")
            .create_permission(Instant::now(), peer_addr)
            .expect("create_permission");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !events
                .iter()
                .any(|e| matches!(e, Event::CreatePermissionResponse(_, p) if *p == peer_addr))
        {
            pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
            srv.poll();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::CreatePermissionResponse(_, p) if *p == peer_addr)),
            "permission failed: {events:?}"
        );

        // Client A -> Peer through relay.
        client
            .relay(relayed)
            .unwrap()
            .send_to(Instant::now(), b"from-wifi-socket-a", peer_addr)
            .unwrap();
        let mut peer_got = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && peer_got.is_none() {
            pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
            srv.poll();
            if let Some((n, from)) = try_recv(&peer_sock, &mut peer_buf) {
                assert_eq!(from, relayed);
                peer_got = Some(peer_buf[..n].to_vec());
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(peer_got.as_deref(), Some(&b"from-wifi-socket-a"[..]));

        // Peer -> Client A through relay.
        events.clear();
        peer_sock.send_to(b"peer-to-wifi-a", relayed).unwrap();
        let mut client_got = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && client_got.is_none() {
            srv.poll();
            pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
            client_got = events.iter().find_map(|e| match e {
                Event::DataIndicationOrChannelData(_, from, data) if *from == peer_addr => {
                    Some(data.to_vec())
                }
                _ => None,
            });
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(client_got.as_deref(), Some(&b"peer-to-wifi-a"[..]));

        // 3. Roam from socket A to socket B (Wi-Fi -> 5G): Refresh carrying MOBILITY-TICKET!
        events.clear();
        client
            .migrate_refresh(Instant::now(), addr_b)
            .expect("migrate_refresh to sock B");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !events
                .iter()
                .any(|e| matches!(e, Event::AllocationMigrated(r) if *r == relayed))
        {
            pump_client_over_socket(&mut client, &sock_b, addr_b, srv.addr, &mut events);
            srv.poll();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::AllocationMigrated(r) if *r == relayed)),
            "expected AllocationMigrated on sock B, got {events:?}"
        );
        assert_eq!(srv.server.metrics().allocations_migrated, 1);
        assert!(srv.events.iter().any(|e| matches!(
            e,
            ServerEvent::AllocationMigrated {
                old_tuple,
                new_tuple,
                relayed: r,
                username,
                ..
            } if old_tuple.client == addr_a
                && new_tuple.client == addr_b
                && *r == relayed
                && username == USER
        )));
        let ticket2 = client
            .mobility_ticket()
            .expect("server rotated MOBILITY-TICKET")
            .to_vec();
        assert_ne!(ticket1, ticket2, "ticket must rotate on migration");

        // 4. Verify Peer -> Relay delivers ONLY to socket B and NOT to old socket A!
        events.clear();
        peer_sock.send_to(b"peer-after-roam-to-b", relayed).unwrap();
        let mut got_on_b = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && got_on_b.is_none() {
            srv.poll();
            pump_client_over_socket(&mut client, &sock_b, addr_b, srv.addr, &mut events);
            got_on_b = events.iter().find_map(|e| match e {
                Event::DataIndicationOrChannelData(_, from, data) if *from == peer_addr => {
                    Some(data.to_vec())
                }
                _ => None,
            });
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(got_on_b.as_deref(), Some(&b"peer-after-roam-to-b"[..]));
        // Old socket A must have received nothing after migration.
        let mut stale_buf = [0u8; 256];
        assert!(
            try_recv(&sock_a, &mut stale_buf).is_none(),
            "old socket A unexpectedly received post-migration traffic"
        );

        // 5. Verify Socket B -> Peer forwarding preserves relay address & permissions!
        client
            .relay(relayed)
            .unwrap()
            .send_to(Instant::now(), b"from-5g-socket-b", peer_addr)
            .unwrap();
        let mut peer_got_b = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && peer_got_b.is_none() {
            pump_client_over_socket(&mut client, &sock_b, addr_b, srv.addr, &mut events);
            srv.poll();
            if let Some((n, from)) = try_recv(&peer_sock, &mut peer_buf) {
                assert_eq!(from, relayed);
                peer_got_b = Some(peer_buf[..n].to_vec());
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(peer_got_b.as_deref(), Some(&b"from-5g-socket-b"[..]));

        // 6. Second consecutive hop B -> C using rotated ticket2, then cleanly release.
        events.clear();
        client
            .migrate_refresh(Instant::now(), addr_c)
            .expect("second migration to sock C");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !events
                .iter()
                .any(|e| matches!(e, Event::AllocationMigrated(r) if *r == relayed))
        {
            pump_client_over_socket(&mut client, &sock_c, addr_c, srv.addr, &mut events);
            srv.poll();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(srv.server.metrics().allocations_migrated, 2);

        client
            .relay(relayed)
            .unwrap()
            .close(Instant::now())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && srv.server.allocation_count() > 0 {
            pump_client_over_socket(&mut client, &sock_c, addr_c, srv.addr, &mut events);
            srv.poll();
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(srv.server.allocation_count(), 0);
        assert!(srv.relays.is_empty());
    }

    /// Sends a raw authenticated Refresh carrying `ticket` from `sock` to `srv`, handling the
    /// initial 401 nonce challenge, and returns the server's STUN response message.
    fn send_raw_mobility_refresh(
        srv: &mut RealUdpServer,
        sock: &UdpSocket,
        ticket: &[u8],
    ) -> Message {
        let mut buf = [0u8; 4096];

        // First send unauthenticated Refresh to obtain a valid nonce + realm from the 401 challenge.
        let mut probe = Message::new();
        probe
            .build(&[
                Box::new(MessageType::new(METHOD_REFRESH, CLASS_REQUEST)),
                Box::new(stun::message::TransactionId::new()),
                Box::new(MobilityTicket::new(ticket.to_vec())),
            ])
            .unwrap();
        sock.send_to(&probe.raw, srv.addr).unwrap();

        let challenge = loop {
            srv.poll();
            if let Some((n, _)) = try_recv(sock, &mut buf) {
                let mut m = Message::new();
                m.raw = buf[..n].to_vec();
                m.decode().unwrap();
                break m;
            }
            thread::sleep(Duration::from_millis(1));
        };
        let mut nonce = Nonce::new(stun::attributes::ATTR_NONCE, String::new());
        nonce.get_from(&challenge).expect("nonce in 401");
        let mut realm = Realm::new(stun::attributes::ATTR_REALM, String::new());
        realm.get_from(&challenge).expect("realm in 401");

        // Now send the properly authenticated Refresh carrying the (tampered/replayed) ticket.
        let prov = provider();
        let integrity = MessageIntegrity::new_long_term_integrity_with_provider(
            USER.to_owned(),
            realm.text.clone(),
            PASS.to_owned(),
            prov.crypto(),
        )
        .expect("long-term integrity");
        let mut req = Message::new();
        req.build(&[
            Box::new(MessageType::new(METHOD_REFRESH, CLASS_REQUEST)),
            Box::new(stun::message::TransactionId::new()),
            Box::new(MobilityTicket::new(ticket.to_vec())),
            Box::new(Username::new(
                stun::attributes::ATTR_USERNAME,
                USER.to_owned(),
            )),
            Box::new(realm),
            Box::new(nonce),
            Box::new(integrity),
        ])
        .unwrap();
        sock.send_to(&req.raw, srv.addr).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            srv.poll();
            if let Some((n, _)) = try_recv(sock, &mut buf) {
                let mut resp = Message::new();
                resp.raw = buf[..n].to_vec();
                resp.decode().unwrap();
                return resp;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("timed out waiting for Refresh error response");
    }

    #[test]
    fn rfc8016_real_udp_negative_tampered_ticket_replay_and_disabled_mobility_405() {
        // Subcase A & B: Tampered ticket & replayed ticket both return 405 Mobility Forbidden
        // while keeping the legitimate allocation completely intact.
        {
            let mut srv = RealUdpServer::new(true);
            let (sock_a, addr_a) = bind_nonblocking_udp();
            let (sock_b, addr_b) = bind_nonblocking_udp();
            let (rogue_sock, _rogue_addr) = bind_nonblocking_udp();
            let (peer_sock, peer_addr) = bind_nonblocking_udp();

            let mut client = Client::new(
                ClientConfig {
                    turn_serv_addr: srv.addr.to_string(),
                    local_addr: addr_a,
                    transport_protocol: TransportProtocol::UDP,
                    username: USER.to_owned(),
                    password: PASS.to_owned(),
                    ..Default::default()
                },
                provider(),
            )
            .unwrap()
            .with_mobility(true);

            let mut events = Vec::new();
            client.allocate(Instant::now()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut relayed_addr = None;
            while Instant::now() < deadline && relayed_addr.is_none() {
                pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
                srv.poll();
                relayed_addr = events.iter().find_map(|e| match e {
                    Event::AllocateResponse(_, a) => Some(*a),
                    _ => None,
                });
                thread::sleep(Duration::from_millis(1));
            }
            let relayed = relayed_addr.expect("allocated");
            let ticket1 = client.mobility_ticket().expect("ticket1").to_vec();

            // Tamper with the ticket MAC -> must get 405 Mobility Forbidden.
            let mut tampered = ticket1.clone();
            let last = tampered.len() - 1;
            tampered[last] ^= 0x5A;
            let resp = send_raw_mobility_refresh(&mut srv, &rogue_sock, &tampered);
            let mut err = ErrorCodeAttribute::default();
            err.get_from(&resp).expect("ERROR-CODE in tampered reply");
            assert_eq!(err.code, CODE_MOBILITY_FORBIDDEN);
            assert_eq!(srv.server.metrics().allocations_migrated, 0);

            // Original allocation on socket A is still intact and creates permission + relays!
            events.clear();
            client
                .relay(relayed)
                .unwrap()
                .create_permission(Instant::now(), peer_addr)
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline
                && !events
                    .iter()
                    .any(|e| matches!(e, Event::CreatePermissionResponse(_, p) if *p == peer_addr))
            {
                pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
                srv.poll();
                thread::sleep(Duration::from_millis(1));
            }
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, Event::CreatePermissionResponse(_, p) if *p == peer_addr))
            );

            // Legitimate migration to socket B consumes ticket1 and rotates to ticket2.
            events.clear();
            client.migrate_refresh(Instant::now(), addr_b).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline
                && !events
                    .iter()
                    .any(|e| matches!(e, Event::AllocationMigrated(r) if *r == relayed))
            {
                pump_client_over_socket(&mut client, &sock_b, addr_b, srv.addr, &mut events);
                srv.poll();
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(srv.server.metrics().allocations_migrated, 1);

            // Replaying consumed ticket1 from rogue_sock must return 405 Mobility Forbidden!
            let replay_resp = send_raw_mobility_refresh(&mut srv, &rogue_sock, &ticket1);
            let mut replay_err = ErrorCodeAttribute::default();
            replay_err
                .get_from(&replay_resp)
                .expect("ERROR-CODE in replay reply");
            assert_eq!(replay_err.code, CODE_MOBILITY_FORBIDDEN);
            assert_eq!(srv.server.metrics().allocations_migrated, 1);

            // Migrated allocation on socket B still relays cleanly after rejected replay.
            events.clear();
            peer_sock.send_to(b"still-alive-on-b", relayed).unwrap();
            let mut got = None;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && got.is_none() {
                srv.poll();
                pump_client_over_socket(&mut client, &sock_b, addr_b, srv.addr, &mut events);
                got = events.iter().find_map(|e| match e {
                    Event::DataIndicationOrChannelData(_, _, d) => Some(d.to_vec()),
                    _ => None,
                });
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(got.as_deref(), Some(&b"still-alive-on-b"[..]));
        }

        // Subcase C: Server with mobility disabled rejects mobility Allocate with 405.
        {
            let mut srv = RealUdpServer::new(false);
            let (sock_a, addr_a) = bind_nonblocking_udp();
            let mut client = Client::new(
                ClientConfig {
                    turn_serv_addr: srv.addr.to_string(),
                    local_addr: addr_a,
                    transport_protocol: TransportProtocol::UDP,
                    username: USER.to_owned(),
                    password: PASS.to_owned(),
                    ..Default::default()
                },
                provider(),
            )
            .unwrap()
            .with_mobility(true);

            let mut events = Vec::new();
            client.allocate(Instant::now()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut got_405 = false;
            while Instant::now() < deadline && !got_405 {
                pump_client_over_socket(&mut client, &sock_a, addr_a, srv.addr, &mut events);
                srv.poll();
                got_405 = events.iter().any(|e| {
                    matches!(
                        e,
                        Event::AllocateError(_, err) if err.code() == Some(CODE_MOBILITY_FORBIDDEN)
                    )
                });
                thread::sleep(Duration::from_millis(1));
            }
            assert!(
                got_405,
                "expected 405 Mobility Forbidden AllocateError, got {events:?}"
            );
            assert_eq!(srv.server.allocation_count(), 0);
        }
    }
}

// ============================================================================
// 2. Real Localhost TCP Proxy Tests: HTTP CONNECT & SOCKS5
// ============================================================================

/// Minimal loopback STUN-over-TCP responder: reads one STUN Binding request and writes back a
/// valid STUN Binding Success response with `XOR-MAPPED-ADDRESS`.
fn spawn_tcp_stun_responder(expected_connections: usize) -> (SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind STUN TCP target");
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for _ in 0..expected_connections {
            let (mut stream, peer) = listener.accept().expect("accept target TCP");
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut hdr = [0u8; 20];
            if stream.read_exact(&mut hdr).is_err() {
                continue;
            }
            let body_len = usize::from(u16::from_be_bytes([hdr[2], hdr[3]]));
            let mut raw = hdr.to_vec();
            if body_len > 0 {
                let mut body = vec![0u8; body_len];
                if stream.read_exact(&mut body).is_err() {
                    continue;
                }
                raw.extend_from_slice(&body);
            }
            let mut req = Message::new();
            req.raw = raw;
            if req.decode().is_ok() && req.typ == BINDING_REQUEST {
                let resp = build_stun_binding_response(&req, peer);
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
            }
        }
    });
    (addr, handle)
}

fn pipe_bidirectional(mut a: TcpStream, mut b: TcpStream) {
    let mut a_read = a.try_clone().unwrap();
    let mut b_write = b.try_clone().unwrap();
    let t1 = thread::spawn(move || {
        let _ = std::io::copy(&mut a_read, &mut b_write);
        let _ = b_write.shutdown(std::net::Shutdown::Write);
    });
    let _ = std::io::copy(&mut b, &mut a);
    let _ = a.shutdown(std::net::Shutdown::Write);
    let _ = t1.join();
}

#[test]
fn http_connect_real_loopback_proxy_auth_407_and_stun_tunnel() {
    let (target_addr, target_handle) = spawn_tcp_stun_responder(1);
    let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind HTTP proxy");
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let expected_auth = format!(
        "Proxy-Authorization: Basic {}",
        BASE64.encode(b"turnuser:s3cr3t")
    );

    // Handle 3 connections: (1) missing auth -> 407, (2) wrong auth -> 407, (3) valid -> 200 tunnel.
    let proxy_handle = thread::spawn(move || {
        for _ in 0..3 {
            let (mut client, _) = proxy_listener.accept().expect("accept proxy client");
            client.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut req_buf = Vec::new();
            let mut byte = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") && req_buf.len() < 4096 {
                if client.read_exact(&mut byte).is_err() {
                    break;
                }
                req_buf.push(byte[0]);
            }
            let req_text = String::from_utf8_lossy(&req_buf);
            let first_line = req_text.lines().next().unwrap_or("");
            let target_str = first_line.split_whitespace().nth(1).unwrap_or("");
            let authorized = req_text
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&expected_auth));
            if !authorized {
                let _ = client.write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                      Proxy-Authenticate: Basic realm=\"corp\"\r\n\r\n",
                );
                let _ = client.flush();
                continue;
            }
            let upstream = TcpStream::connect(target_str).expect("proxy connect to target");
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .unwrap();
            client.flush().unwrap();
            pipe_bidirectional(client, upstream);
        }
    });

    // 1. Unauthenticated CONNECT -> 407 AuthRequired.
    {
        let mut stream = TcpStream::connect(proxy_addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = HttpConnectProxy::new("127.0.0.1", target_addr.port());
        let req = proxy.build_request().unwrap();
        stream.write_all(&req).unwrap();
        let mut buf = [0u8; 512];
        let res = loop {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);
            match proxy.feed(&buf[..n]).unwrap() {
                HttpConnectResult::NeedMoreData => continue,
                other => break other,
            }
        };
        assert_eq!(
            res,
            HttpConnectResult::AuthRequired {
                status: 407,
                reason: "Proxy Authentication Required".to_owned(),
            }
        );
        assert_eq!(proxy.state(), HttpConnectState::AuthRequired);
    }

    // 2. Wrong password -> 407 AuthRequired.
    {
        let mut stream = TcpStream::connect(proxy_addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = HttpConnectProxy::new("127.0.0.1", target_addr.port())
            .with_credentials("turnuser", "wrongpass");
        let req = proxy.build_request().unwrap();
        stream.write_all(&req).unwrap();
        let mut buf = [0u8; 512];
        let res = loop {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);
            match proxy.feed(&buf[..n]).unwrap() {
                HttpConnectResult::NeedMoreData => continue,
                other => break other,
            }
        };
        assert!(matches!(
            res,
            HttpConnectResult::AuthRequired { status: 407, .. }
        ));
    }

    // 3. Valid Basic credentials -> 200 Established -> relay real STUN Binding request/response!
    {
        let mut stream = TcpStream::connect(proxy_addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = HttpConnectProxy::new("127.0.0.1", target_addr.port())
            .with_credentials("turnuser", "s3cr3t");
        let req = proxy.build_request().unwrap();
        stream.write_all(&req).unwrap();
        let mut buf = [0u8; 512];
        let trailing = loop {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0);
            match proxy.feed(&buf[..n]).unwrap() {
                HttpConnectResult::NeedMoreData => continue,
                HttpConnectResult::Established { trailing } => break trailing,
                other => panic!("unexpected CONNECT result: {other:?}"),
            }
        };
        assert_eq!(proxy.state(), HttpConnectState::Established);

        let (stun_req, stun_wire) = build_stun_binding_request();
        stream.write_all(&stun_wire).unwrap();
        stream.flush().unwrap();

        let mut resp_bytes = trailing;
        let mut tmp = [0u8; 256];
        while resp_bytes.len() < 20 {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0);
            resp_bytes.extend_from_slice(&tmp[..n]);
        }
        let expected_len = 20 + usize::from(u16::from_be_bytes([resp_bytes[2], resp_bytes[3]]));
        while resp_bytes.len() < expected_len {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0);
            resp_bytes.extend_from_slice(&tmp[..n]);
        }
        let mut resp = Message::new();
        resp.raw = resp_bytes[..expected_len].to_vec();
        resp.decode().expect("decode tunnelled STUN response");
        assert_eq!(resp.typ, BINDING_SUCCESS);
        assert_eq!(resp.transaction_id, stun_req.transaction_id);
        let mut mapped = XorMappedAddress::default();
        use stun::message::Getter;
        mapped.get_from(&resp).expect("XOR-MAPPED-ADDRESS");
        assert_eq!(mapped.ip, std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    proxy_handle.join().expect("proxy thread");
    target_handle.join().expect("target thread");
}

fn drive_socks5_tcp(
    stream: &mut TcpStream,
    proxy: &mut Socks5Proxy,
) -> rtci_turn::Result<Socks5Step> {
    let first = proxy.start()?;
    stream.write_all(&first).unwrap();
    stream.flush().unwrap();

    let mut buf = [0u8; 512];
    loop {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0, "SOCKS5 proxy closed connection unexpectedly");
        match proxy.feed(&buf[..n])? {
            Socks5Step::NeedMoreData => continue,
            Socks5Step::Send(out) => {
                stream.write_all(&out).unwrap();
                stream.flush().unwrap();
            }
            established @ Socks5Step::Established { .. } => return Ok(established),
            other => panic!("unexpected Socks5Step: {other:?}"),
        }
    }
}

#[test]
fn socks5_real_loopback_proxy_no_auth_userpass_error_and_udp_associate() {
    let (target_addr, target_handle) = spawn_tcp_stun_responder(2);

    // Loopback UDP STUN responder for SOCKS5 UDP ASSOCIATE test.
    let udp_stun = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp_stun.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let udp_stun_addr = udp_stun.local_addr().unwrap();
    let udp_stun_handle = thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let (n, from) = udp_stun.recv_from(&mut buf).expect("UDP STUN recv");
        let mut req = Message::new();
        req.raw = buf[..n].to_vec();
        req.decode().expect("decode UDP STUN");
        let resp = build_stun_binding_response(&req, from);
        udp_stun.send_to(&resp, from).expect("UDP STUN send");
    });

    // Minimal loopback SOCKS5 proxy handling 5 sequential sessions:
    //   1. No-Auth CONNECT -> target_addr (STUN tunnel)
    //   2. UserPass CONNECT (alice:wonderland) -> target_addr (STUN tunnel)
    //   3. UserPass CONNECT (alice:badpass) -> RFC 1929 auth failure (0x01)
    //   4. No-Auth CONNECT (port 1) -> Connection Refused (0x05)
    //   5. No-Auth UDP ASSOCIATE -> real loopback UDP relay forwarding one STUN exchange
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_handle = thread::spawn(move || {
        for session_idx in 0..5 {
            let (mut s, _) = proxy_listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).ok();

            // Read greeting: VER, NMETHODS, METHODS...
            let mut ghdr = [0u8; 2];
            s.read_exact(&mut ghdr).unwrap();
            assert_eq!(ghdr[0], 0x05);
            let mut methods = vec![0u8; usize::from(ghdr[1])];
            s.read_exact(&mut methods).unwrap();

            let require_auth = session_idx == 1 || session_idx == 2;
            if require_auth {
                assert!(methods.contains(&0x02));
                s.write_all(&[0x05, 0x02]).unwrap();
                let mut ahdr = [0u8; 2];
                s.read_exact(&mut ahdr).unwrap();
                assert_eq!(ahdr[0], 0x01);
                let mut uname = vec![0u8; usize::from(ahdr[1])];
                s.read_exact(&mut uname).unwrap();
                let mut plen = [0u8; 1];
                s.read_exact(&mut plen).unwrap();
                let mut pass = vec![0u8; usize::from(plen[0])];
                s.read_exact(&mut pass).unwrap();
                if uname == b"alice" && pass == b"wonderland" {
                    s.write_all(&[0x01, 0x00]).unwrap();
                } else {
                    s.write_all(&[0x01, 0x01]).unwrap();
                    continue;
                }
            } else {
                s.write_all(&[0x05, 0x00]).unwrap();
            }

            // Read SOCKS5 request: VER, CMD, RSV, ATYP, DST.ADDR, DST.PORT
            let mut rhdr = [0u8; 4];
            s.read_exact(&mut rhdr).unwrap();
            assert_eq!(rhdr[0], 0x05);
            let cmd = rhdr[1];
            let atyp = rhdr[3];
            let dst_addr = match atyp {
                0x01 => {
                    let mut raw = [0u8; 6];
                    s.read_exact(&mut raw).unwrap();
                    SocketAddr::from((
                        Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]),
                        u16::from_be_bytes([raw[4], raw[5]]),
                    ))
                }
                other => panic!("unexpected atyp 0x{other:02x}"),
            };

            if session_idx == 3 {
                // Reply 0x05 Connection Refused.
                s.write_all(&[0x05, 0x05, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                    .unwrap();
                continue;
            }

            if cmd == 0x01 {
                let upstream = TcpStream::connect(dst_addr).unwrap();
                let bnd = upstream.local_addr().unwrap();
                let SocketAddr::V4(v4) = bnd else {
                    unreachable!()
                };
                let mut reply = vec![0x05, 0x00, 0x00, 0x01];
                reply.extend_from_slice(&v4.ip().octets());
                reply.extend_from_slice(&v4.port().to_be_bytes());
                s.write_all(&reply).unwrap();
                pipe_bidirectional(s, upstream);
            } else if cmd == 0x03 {
                // UDP ASSOCIATE: bind a loopback UDP relay socket and forward one round-trip.
                let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
                relay.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let SocketAddr::V4(v4) = relay.local_addr().unwrap() else {
                    unreachable!()
                };
                let mut reply = vec![0x05, 0x00, 0x00, 0x01];
                reply.extend_from_slice(&v4.ip().octets());
                reply.extend_from_slice(&v4.port().to_be_bytes());
                s.write_all(&reply).unwrap();

                let mut buf = [0u8; 2048];
                let (n, client_udp) = relay.recv_from(&mut buf).unwrap();
                let (target, payload) = decode_socks5_udp_datagram(&buf[..n]).unwrap();
                let Socks5Addr::Ipv4(tip, tport) = target else {
                    panic!("expected IPv4 UDP target")
                };
                relay
                    .send_to(payload, SocketAddr::from((tip, tport)))
                    .unwrap();
                let (rn, peer_from) = relay.recv_from(&mut buf).unwrap();
                let wrapped =
                    encode_socks5_udp_datagram(&Socks5Addr::from(peer_from), &buf[..rn]).unwrap();
                relay.send_to(&wrapped, client_udp).unwrap();
            }
        }
    });

    // Helper: exchange a real STUN Binding request/response over an established TCP tunnel.
    let assert_stun_over_tcp = |stream: &mut TcpStream, mut resp_bytes: Vec<u8>| {
        let (stun_req, stun_wire) = build_stun_binding_request();
        stream.write_all(&stun_wire).unwrap();
        stream.flush().unwrap();
        let mut tmp = [0u8; 256];
        while resp_bytes.len() < 20 {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0);
            resp_bytes.extend_from_slice(&tmp[..n]);
        }
        let total = 20 + usize::from(u16::from_be_bytes([resp_bytes[2], resp_bytes[3]]));
        while resp_bytes.len() < total {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0);
            resp_bytes.extend_from_slice(&tmp[..n]);
        }
        let mut resp = Message::new();
        resp.raw = resp_bytes[..total].to_vec();
        resp.decode().unwrap();
        assert_eq!(resp.typ, BINDING_SUCCESS);
        assert_eq!(resp.transaction_id, stun_req.transaction_id);
    };

    // Session 1: No-Auth SOCKS5 CONNECT + STUN tunnel.
    {
        let mut stream = TcpStream::connect(proxy_addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = Socks5Proxy::new(Socks5Command::Connect, Socks5Addr::from(target_addr));
        let Socks5Step::Established { trailing, .. } =
            drive_socks5_tcp(&mut stream, &mut proxy).unwrap()
        else {
            panic!("expected Established");
        };
        assert_stun_over_tcp(&mut stream, trailing);
    }

    // Session 2: RFC 1929 Username/Password SOCKS5 CONNECT + STUN tunnel.
    {
        let mut stream = TcpStream::connect(proxy_addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = Socks5Proxy::new(Socks5Command::Connect, Socks5Addr::from(target_addr))
            .with_credentials("alice", "wonderland");
        let Socks5Step::Established { trailing, .. } =
            drive_socks5_tcp(&mut stream, &mut proxy).unwrap()
        else {
            panic!("expected Established");
        };
        assert_stun_over_tcp(&mut stream, trailing);
    }

    // Session 3: Wrong RFC 1929 password -> auth error + Failed(0x01).
    {
        let mut stream = TcpStream::connect(proxy_addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = Socks5Proxy::new(Socks5Command::Connect, Socks5Addr::from(target_addr))
            .with_credentials("alice", "badpass");
        assert!(drive_socks5_tcp(&mut stream, &mut proxy).is_err());
        assert_eq!(proxy.state(), &Socks5State::Failed(0x01));
    }

    // Session 4: Connection Refused reply -> error + Failed(0x05).
    {
        let mut stream = TcpStream::connect(proxy_addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = Socks5Proxy::new(
            Socks5Command::Connect,
            Socks5Addr::Ipv4(Ipv4Addr::LOCALHOST, 1),
        );
        assert!(drive_socks5_tcp(&mut stream, &mut proxy).is_err());
        assert_eq!(proxy.state(), &Socks5State::Failed(0x05));
    }

    // Session 5: SOCKS5 UDP ASSOCIATE + RFC 1928 §7 framed STUN round-trip over real UDP!
    {
        let mut ctrl = TcpStream::connect(proxy_addr).unwrap();
        ctrl.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut proxy = Socks5Proxy::new(
            Socks5Command::UdpAssociate,
            Socks5Addr::Ipv4(Ipv4Addr::UNSPECIFIED, 0),
        );
        let Socks5Step::Established { bound_addr, .. } =
            drive_socks5_tcp(&mut ctrl, &mut proxy).unwrap()
        else {
            panic!("expected UDP ASSOCIATE Established");
        };
        let Socks5Addr::Ipv4(relay_ip, relay_port) = bound_addr else {
            panic!("expected IPv4 UDP relay addr, got {bound_addr:?}");
        };
        let udp_relay = SocketAddr::from((relay_ip, relay_port));

        let client_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        client_udp
            .set_read_timeout(Some(Duration::from_secs(5)))
            .ok();
        let (stun_req, stun_wire) = build_stun_binding_request();
        let framed =
            encode_socks5_udp_datagram(&Socks5Addr::from(udp_stun_addr), &stun_wire).unwrap();
        client_udp.send_to(&framed, udp_relay).unwrap();

        let mut buf = [0u8; 2048];
        let (n, from) = client_udp.recv_from(&mut buf).unwrap();
        assert_eq!(from, udp_relay);
        let (src_addr, inner) = decode_socks5_udp_datagram(&buf[..n]).unwrap();
        assert_eq!(src_addr, Socks5Addr::from(udp_stun_addr));

        let mut resp = Message::new();
        resp.raw = inner.to_vec();
        resp.decode().unwrap();
        assert_eq!(resp.typ, BINDING_SUCCESS);
        assert_eq!(resp.transaction_id, stun_req.transaction_id);
    }

    proxy_handle.join().expect("SOCKS5 proxy thread");
    target_handle.join().expect("TCP STUN target thread");
    udp_stun_handle.join().expect("UDP STUN target thread");
}
