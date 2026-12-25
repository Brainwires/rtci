//! This crate's TURN client against the server core, wired together in memory: the same
//! protocol from both sides, with no scripted answers.
use super::*;

use bytes::BytesMut;
use sansio::Protocol;
use shared::{TransportContext, TransportMessage};

use crate::client::{Client, ClientConfig, Event};

const USER: &str = "carol";
const PASSWORD: &str = "lantern";

fn addr(s: &str) -> SocketAddr {
    s.parse().expect("a socket address")
}

fn listener() -> SocketAddr {
    addr("192.0.2.100:3478")
}

fn relayed() -> SocketAddr {
    addr("192.0.2.100:50000")
}

fn peer() -> SocketAddr {
    addr("198.51.100.20:6000")
}

struct Net {
    client: Client,
    server: Server,
    tuple: FiveTuple,
    relay: Option<RelayId>,
    to_peers: Vec<(SocketAddr, Vec<u8>)>,
    events: Vec<Event>,
    closed: Vec<RelayId>,
}

impl Net {
    fn new(protocol: TransportProtocol, now: Instant) -> Self {
        let provider = crypto::default_provider().expect("a built-in crypto provider for tests");
        let local = addr("192.0.2.1:40000");
        let client = Client::new(
            ClientConfig {
                turn_serv_addr: listener().to_string(),
                local_addr: local,
                transport_protocol: protocol,
                username: USER.to_owned(),
                password: PASSWORD.to_owned(),
                ..Default::default()
            },
            provider.clone(),
        )
        .unwrap();
        let server = Server::new(
            ServerConfig {
                realm: "example.org".to_owned(),
                credentials: Credentials::new().with_user(USER, PASSWORD),
                own_addresses: vec![listener()],
                peer_policy: PeerPolicy::new().allow("198.51.100.0/24".parse().unwrap()),
                ..Default::default()
            },
            provider,
            now,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        )
        .unwrap();
        Self {
            client,
            server,
            tuple: FiveTuple {
                client: local,
                server: listener(),
                protocol,
            },
            relay: None,
            to_peers: vec![],
            events: vec![],
            closed: vec![],
        }
    }

    /// Moves everything either side has queued to the other until both are quiet.
    fn pump(&mut self, now: Instant) {
        for _ in 0..100 {
            let mut moved = false;
            while let Some(transmit) = self.client.poll_write() {
                assert_eq!(transmit.transport.peer_addr, listener());
                self.server
                    .handle_client(now, self.tuple, &transmit.message[..]);
                moved = true;
            }
            while let Some(output) = self.server.poll_output() {
                moved = true;
                match output {
                    Output::ToClient { tuple, data } => {
                        assert_eq!(tuple, self.tuple);
                        self.client
                            .handle_read(TransportMessage {
                                now,
                                transport: TransportContext {
                                    local_addr: self.tuple.client,
                                    peer_addr: listener(),
                                    transport_protocol: self.tuple.protocol,
                                    ecn: None,
                                },
                                message: BytesMut::from(&data[..]),
                            })
                            .unwrap();
                    }
                    Output::OpenRelay { relay, family, .. } => {
                        assert_eq!(family, AddressFamily::Ipv4);
                        self.relay = Some(relay);
                        self.server.relay_opened(now, relay, Some(relayed()));
                    }
                    Output::ToPeer { relay, peer, data } => {
                        assert_eq!(Some(relay), self.relay);
                        self.to_peers.push((peer, data));
                    }
                    Output::CloseRelay { relay } => self.closed.push(relay),
                    _ => {}
                }
            }
            while let Some(event) = self.client.poll_event() {
                self.events.push(event);
            }
            if !moved {
                return;
            }
        }
        panic!("the client and the server do not settle");
    }

    /// Runs both sides' timers, a second at a time, from `from` to `until`.
    fn run(&mut self, from: Instant, until: Instant) {
        let mut now = from;
        while now <= until {
            if self.client.poll_timeout().is_some_and(|t| t <= now) {
                self.client.handle_timeout(now).unwrap();
            }
            if self.server.poll_timeout().is_some_and(|t| t <= now) {
                self.server.handle_timeout(now);
            }
            self.pump(now);
            now += Duration::from_secs(1);
        }
    }

    fn take_data(&mut self) -> Vec<(Option<u16>, SocketAddr, Vec<u8>)> {
        let mut out = vec![];
        self.events.retain(|e| match e {
            Event::DataIndicationOrChannelData(channel, from, data) => {
                out.push((channel.map(|c| c.0), *from, data.to_vec()));
                false
            }
            _ => true,
        });
        out
    }
}

fn round_trip(protocol: TransportProtocol) {
    let t0 = Instant::now();
    let mut net = Net::new(protocol, t0);

    let tid = net.client.allocate(t0).unwrap();
    net.pump(t0);
    let allocated = net.events.iter().find_map(|e| match e {
        Event::AllocateResponse(id, addr) if *id == tid => Some(*addr),
        _ => None,
    });
    assert_eq!(allocated, Some(relayed()), "{:?}", net.events);
    let relay = net.relay.expect("a relay socket was opened");
    assert_eq!(
        net.server.metrics().challenges,
        1,
        "one 401, then authenticated"
    );

    // Permission, Send indication out, Data indication back.
    net.client
        .relay(relayed())
        .unwrap()
        .create_permission(t0, peer())
        .unwrap();
    net.pump(t0);
    assert!(
        net.events
            .iter()
            .any(|e| matches!(e, Event::CreatePermissionResponse(_, p) if *p == peer())),
        "{:?}",
        net.events
    );
    // The peer first, before the client has sent anything: no channel is bound yet, so the
    // server relays it as a Data indication. (The client binds a channel for every peer it
    // sends to, after which the server uses ChannelData, RFC 8656 section 12.)
    net.server.handle_peer(t0, relay, peer(), b"world");
    net.pump(t0);
    assert_eq!(net.take_data(), vec![(None, peer(), b"world".to_vec())]);
    net.client
        .relay(relayed())
        .unwrap()
        .send_to(t0, b"hello", peer())
        .unwrap();
    net.pump(t0);
    assert_eq!(net.to_peers, vec![(peer(), b"hello".to_vec())]);

    // A channel: ChannelData both ways.
    net.client
        .relay(relayed())
        .unwrap()
        .bind_channel(t0, peer())
        .unwrap();
    net.pump(t0);
    assert!(
        net.client
            .relay(relayed())
            .unwrap()
            .channel_ready(t0, peer())
    );
    net.to_peers.clear();
    net.client
        .relay(relayed())
        .unwrap()
        .send_to(t0, b"over the channel", peer())
        .unwrap();
    net.pump(t0);
    assert_eq!(net.to_peers, vec![(peer(), b"over the channel".to_vec())]);
    net.server.handle_peer(t0, relay, peer(), b"and back");
    net.pump(t0);
    let data = net.take_data();
    assert_eq!(data.len(), 1);
    assert!(data[0].0.is_some(), "as ChannelData");
    assert_eq!(data[0].2, b"and back");

    // Twenty minutes: the client refreshes the allocation, the permission and the channel,
    // and the server keeps all three.
    let later = t0 + Duration::from_secs(20 * 60);
    net.run(t0, later);
    assert!(
        !net.events.iter().any(|e| matches!(
            e,
            Event::AllocationLost(..) | Event::PermissionLost(..) | Event::RefreshError(..)
        )),
        "{:?}",
        net.events
    );
    assert_eq!(net.server.allocation_count(), 1);
    net.server.handle_peer(later, relay, peer(), b"still here");
    net.pump(later);
    let data = net.take_data();
    assert_eq!(data.len(), 1, "{:?}", net.events);
    assert_eq!(data[0].2, b"still here");

    // Released: Refresh with LIFETIME 0, and the relay socket is closed.
    net.client.relay(relayed()).unwrap().close(later).unwrap();
    net.pump(later);
    assert_eq!(net.server.allocation_count(), 0);
    assert_eq!(net.closed, vec![relay]);
}

#[test]
fn the_turn_client_allocates_and_relays_through_the_server_over_udp() {
    round_trip(TransportProtocol::UDP);
}

#[test]
fn the_turn_client_allocates_and_relays_through_the_server_over_tcp() {
    round_trip(TransportProtocol::TCP);
}

#[test]
fn the_turn_client_is_refused_a_denied_peer() {
    let t0 = Instant::now();
    let mut net = Net::new(TransportProtocol::UDP, t0);
    net.client.allocate(t0).unwrap();
    net.pump(t0);
    let metadata = addr("169.254.169.254:80");
    net.client
        .relay(relayed())
        .unwrap()
        .create_permission(t0, metadata)
        .unwrap();
    net.pump(t0);
    assert!(
        net.events
            .iter()
            .any(|e| matches!(e, Event::CreatePermissionError(..))),
        "{:?}",
        net.events
    );
    assert_eq!(net.server.metrics().peers_denied, 1);
}

#[test]
fn rfc8016_turn_mobility_e2e_migration_and_405_enforcement() {
    use crate::client::RequestError;
    use crate::proto::{CODE_MOBILITY_FORBIDDEN, MobilityTicket};

    let t0 = Instant::now();
    let provider = crypto::default_provider().expect("a built-in crypto provider for tests");
    let local1 = addr("192.0.2.1:40000");
    let local2 = addr("198.51.100.77:51000");
    let mallory_addr = addr("203.0.113.99:55555");

    let mut client = Client::new(
        ClientConfig {
            turn_serv_addr: listener().to_string(),
            local_addr: local1,
            transport_protocol: TransportProtocol::UDP,
            username: USER.to_owned(),
            password: PASSWORD.to_owned(),
            ..Default::default()
        },
        provider.clone(),
    )
    .unwrap()
    .with_mobility(true);

    let mut server = Server::new(
        ServerConfig {
            realm: "example.org".to_owned(),
            credentials: Credentials::new()
                .with_user(USER, PASSWORD)
                .with_user("mallory", "evilpass"),
            own_addresses: vec![listener()],
            peer_policy: PeerPolicy::new().allow("198.51.100.0/24".parse().unwrap()),
            ..Default::default()
        },
        provider.clone(),
        t0,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
    )
    .unwrap()
    .with_mobility(true);

    let mut relay_id: Option<RelayId> = None;
    let mut to_peers: Vec<(SocketAddr, Vec<u8>)> = Vec::new();
    let mut events: Vec<Event> = Vec::new();
    let mut server_events: Vec<ServerEvent> = Vec::new();

    let pump = |client: &mut Client,
                server: &mut Server,
                relay_id: &mut Option<RelayId>,
                to_peers: &mut Vec<(SocketAddr, Vec<u8>)>,
                events: &mut Vec<Event>,
                server_events: &mut Vec<ServerEvent>,
                now: Instant| {
        for _ in 0..100 {
            let mut moved = false;
            while let Some(transmit) = client.poll_write() {
                let tuple = FiveTuple {
                    client: transmit.transport.local_addr,
                    server: transmit.transport.peer_addr,
                    protocol: transmit.transport.transport_protocol,
                };
                server.handle_client(now, tuple, &transmit.message[..]);
                moved = true;
            }
            while let Some(output) = server.poll_output() {
                moved = true;
                match output {
                    Output::ToClient { tuple, data } => {
                        client
                            .handle_read(TransportMessage {
                                now,
                                transport: TransportContext {
                                    local_addr: tuple.client,
                                    peer_addr: tuple.server,
                                    transport_protocol: tuple.protocol,
                                    ecn: None,
                                },
                                message: BytesMut::from(&data[..]),
                            })
                            .unwrap();
                    }
                    Output::OpenRelay { relay, .. } => {
                        *relay_id = Some(relay);
                        server.relay_opened(now, relay, Some(relayed()));
                    }
                    Output::ToPeer { peer, data, .. } => to_peers.push((peer, data)),
                    Output::Event(ev) => server_events.push(ev),
                    _ => {}
                }
            }
            while let Some(ev) = client.poll_event() {
                events.push(ev);
            }
            if !moved {
                return;
            }
        }
        panic!("mobility client/server did not settle");
    };

    // 1. Allocate with empty MOBILITY-TICKET.
    let tid = client.allocate(t0).unwrap();
    pump(
        &mut client,
        &mut server,
        &mut relay_id,
        &mut to_peers,
        &mut events,
        &mut server_events,
        t0,
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::AllocateResponse(id, a) if *id == tid && *a == relayed())),
        "{events:?}"
    );
    let ticket1 = client
        .mobility_ticket()
        .expect("server must issue MOBILITY-TICKET on Allocate")
        .to_vec();
    assert!(!ticket1.is_empty());
    let relay = relay_id.expect("relay opened");

    // 2. Create permission, bind channel, and relay data before roaming.
    client
        .relay(relayed())
        .unwrap()
        .create_permission(t0, peer())
        .unwrap();
    pump(
        &mut client,
        &mut server,
        &mut relay_id,
        &mut to_peers,
        &mut events,
        &mut server_events,
        t0,
    );
    client
        .relay(relayed())
        .unwrap()
        .bind_channel(t0, peer())
        .unwrap();
    pump(
        &mut client,
        &mut server,
        &mut relay_id,
        &mut to_peers,
        &mut events,
        &mut server_events,
        t0,
    );
    client
        .relay(relayed())
        .unwrap()
        .send_to(t0, b"before-handover", peer())
        .unwrap();
    pump(
        &mut client,
        &mut server,
        &mut relay_id,
        &mut to_peers,
        &mut events,
        &mut server_events,
        t0,
    );
    assert_eq!(to_peers, vec![(peer(), b"before-handover".to_vec())]);
    to_peers.clear();
    events.clear();

    // 3. Client IP:port changes (Wi-Fi -> 5G): send migration Refresh carrying ticket1.
    let t1 = t0 + Duration::from_secs(5);
    client.migrate_refresh(t1, local2).unwrap();
    pump(
        &mut client,
        &mut server,
        &mut relay_id,
        &mut to_peers,
        &mut events,
        &mut server_events,
        t1,
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::AllocationMigrated(a) if *a == relayed())),
        "expected AllocationMigrated client event, got {events:?}"
    );
    assert!(
        server_events.iter().any(|e| matches!(
            e,
            ServerEvent::AllocationMigrated {
                old_tuple,
                new_tuple,
                relayed: r,
                username,
                ..
            } if old_tuple.client == local1
                && new_tuple.client == local2
                && *r == relayed()
                && username == USER
        )),
        "expected AllocationMigrated server event, got {server_events:?}"
    );
    assert_eq!(server.metrics().allocations_migrated, 1);
    assert_eq!(server.allocation_count(), 1);
    let ticket2 = client
        .mobility_ticket()
        .expect("server must rotate MOBILITY-TICKET on migration Refresh")
        .to_vec();
    assert_ne!(ticket1, ticket2, "ticket must rotate on migration");

    // 4. Relay data continues seamlessly on the SAME relayed IP:port with existing channel & permission!
    events.clear();
    client
        .relay(relayed())
        .unwrap()
        .send_to(t1, b"after-handover", peer())
        .unwrap();
    pump(
        &mut client,
        &mut server,
        &mut relay_id,
        &mut to_peers,
        &mut events,
        &mut server_events,
        t1,
    );
    assert_eq!(to_peers, vec![(peer(), b"after-handover".to_vec())]);

    server.handle_peer(t1, relay, peer(), b"peer-to-new-5tuple");
    let mut forwarded_tuple = None;
    let mut forwarded_data = None;
    while let Some(out) = server.poll_output() {
        if let Output::ToClient { tuple, data } = out {
            forwarded_tuple = Some(tuple);
            forwarded_data = Some(data);
        }
    }
    assert_eq!(
        forwarded_tuple.expect("peer data forwarded").client,
        local2,
        "peer traffic must now go to the migrated client 5-tuple"
    );
    client
        .handle_read(TransportMessage {
            now: t1,
            transport: TransportContext {
                local_addr: local2,
                peer_addr: listener(),
                transport_protocol: TransportProtocol::UDP,
                ecn: None,
            },
            message: BytesMut::from(&forwarded_data.unwrap()[..]),
        })
        .unwrap();
    let recv = client.poll_event().expect("client received peer data");
    assert!(matches!(
        recv,
        Event::DataIndicationOrChannelData(Some(_), p, ref d)
            if p == peer() && d.as_ref() == b"peer-to-new-5tuple"
    ));

    // 5. Security checks: wrong user, replayed old ticket, and forged ticket all get 405!
    let send_raw_refresh = |server: &mut Server,
                            from: SocketAddr,
                            user: &str,
                            pass: &str,
                            ticket: &[u8],
                            now: Instant|
     -> ErrorCode {
        let tuple = FiveTuple {
            client: from,
            server: listener(),
            protocol: TransportProtocol::UDP,
        };
        // Step 1: get a fresh nonce for `tuple` via unauthenticated Refresh.
        let mut probe = Message::new();
        probe
            .build(&[
                Box::new(MessageType::new(METHOD_REFRESH, CLASS_REQUEST)),
                Box::new(TransactionId::new()),
                Box::new(FINGERPRINT),
            ])
            .unwrap();
        server.handle_client(now, tuple, &probe.raw);
        let challenge_raw = loop {
            match server.poll_output().expect("401 challenge") {
                Output::ToClient { data, .. } => break data,
                _ => continue,
            }
        };
        let mut challenge = Message::new();
        challenge.raw = challenge_raw;
        challenge.decode().unwrap();
        let nonce = TextAttribute::get_from_as(&challenge, ATTR_NONCE)
            .unwrap()
            .text;
        let realm = TextAttribute::get_from_as(&challenge, ATTR_REALM)
            .unwrap()
            .text;

        // Step 2: send authenticated Refresh carrying `ticket`.
        let key = long_term_key(
            PASSWORD_ALGORITHM_MD5,
            user,
            &realm,
            pass,
            provider.crypto(),
        )
        .unwrap();
        let mut req = Message::new();
        req.build(&[
            Box::new(MessageType::new(METHOD_REFRESH, CLASS_REQUEST)),
            Box::new(TransactionId::new()),
            Box::new(Lifetime(Duration::from_secs(600))),
            Box::new(MobilityTicket::new(ticket.to_vec())),
            Box::new(TextAttribute::new(ATTR_USERNAME, user.to_owned())),
            Box::new(TextAttribute::new(ATTR_REALM, realm)),
            Box::new(TextAttribute::new(ATTR_NONCE, nonce)),
            Box::new(MessageIntegrity::new_raw_integrity_with_provider(
                key,
                provider.crypto(),
            )),
            Box::new(FINGERPRINT),
        ])
        .unwrap();
        server.handle_client(now, tuple, &req.raw);
        let resp_raw = loop {
            match server.poll_output().expect("error response") {
                Output::ToClient { data, .. } => break data,
                _ => continue,
            }
        };
        let mut resp = Message::new();
        resp.raw = resp_raw;
        resp.decode().unwrap();
        assert_eq!(resp.typ.class, CLASS_ERROR_RESPONSE);
        let mut ec = ErrorCodeAttribute::default();
        ec.get_from(&resp).unwrap();
        ec.code
    };

    // Wrong user ("mallory") presenting carol's live ticket2 -> 405 Mobility Forbidden.
    assert_eq!(
        send_raw_refresh(
            &mut server,
            mallory_addr,
            "mallory",
            "evilpass",
            &ticket2,
            t1
        ),
        CODE_MOBILITY_FORBIDDEN
    );
    // Replaying old rotated ticket1 as carol -> 405 Mobility Forbidden.
    assert_eq!(
        send_raw_refresh(&mut server, mallory_addr, USER, PASSWORD, &ticket1, t1),
        CODE_MOBILITY_FORBIDDEN
    );
    // Forged/corrupted ticket -> 405 Mobility Forbidden.
    let mut forged = ticket2.clone();
    forged[20] ^= 0xFF;
    assert_eq!(
        send_raw_refresh(&mut server, mallory_addr, USER, PASSWORD, &forged, t1),
        CODE_MOBILITY_FORBIDDEN
    );

    // 6. Server with `.with_mobility(false)` rejects Allocate with MOBILITY-TICKET using 405.
    let mut disabled_server = Server::new(
        ServerConfig {
            realm: "example.org".to_owned(),
            credentials: Credentials::new().with_user(USER, PASSWORD),
            own_addresses: vec![listener()],
            ..Default::default()
        },
        provider.clone(),
        t0,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
    )
    .unwrap()
    .with_mobility(false);
    let mut c2 = Client::new(
        ClientConfig {
            turn_serv_addr: listener().to_string(),
            local_addr: local1,
            transport_protocol: TransportProtocol::UDP,
            username: USER.to_owned(),
            password: PASSWORD.to_owned(),
            ..Default::default()
        },
        provider,
    )
    .unwrap()
    .with_mobility(true);
    let mut ev2 = Vec::new();
    let mut sev2 = Vec::new();
    let mut tp2 = Vec::new();
    let mut rid2 = None;
    c2.allocate(t0).unwrap();
    pump(
        &mut c2,
        &mut disabled_server,
        &mut rid2,
        &mut tp2,
        &mut ev2,
        &mut sev2,
        t0,
    );
    assert!(
        ev2.iter().any(|e| matches!(
            e,
            Event::AllocateError(_, RequestError::Rejected(r)) if r.code == CODE_MOBILITY_FORBIDDEN
        )),
        "expected 405 Mobility Forbidden when server disables mobility, got {ev2:?}"
    );
}
