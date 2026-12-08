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
