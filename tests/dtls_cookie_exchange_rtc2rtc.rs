//! The DTLS server of a peer connection answers the first ClientHello: no cookie exchange by
//! default, one with `SettingEngineBuilder::with_dtls_cookie_exchange(true)` (the `StrictRfc`
//! profile). Two `rtci` peer connections in virtual time, a fixed one-way delay, the offerer the
//! DTLS server (the answer takes `active`, RFC 8842 section 5.3).
//!
//! RFC 9147 section 5.1 (RFC 6347 section 4.2.1 says the same without the example): "If the
//! server is being operated in an environment where amplification is not a problem, e.g.,
//! where ICE [RFC8445] has been used to establish bidirectional connectivity, the server MAY be
//! configured not to perform a cookie exchange." Without it the client's first flight is one
//! ClientHello, and the handshake is one round trip shorter: DTLS 1.3 completes at the client
//! one round trip after its ClientHello instead of two, DTLS 1.2 after two instead of three.

use anyhow::{Result, bail};
use dtls::cipher_suite::CipherSuiteId;
use rtci::peer_connection::RTCPeerConnection;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::BehaviourProfile;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::RTCPeerConnectionEvent;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCDtlsTransportState, RTCIceCandidate,
    RTCIceCandidateInit,
};
use rtci::sansio::Protocol;
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// One way across the in-memory network.
const LATENCY: Duration = Duration::from_millis(25);
/// A round trip.
const ROUND_TRIP: Duration = Duration::from_millis(50);

/// The random of a HelloRetryRequest, SHA-256 of "HelloRetryRequest" (RFC 8446 section 4.1.3).
const HELLO_RETRY_REQUEST_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

fn host(addr: SocketAddr) -> Result<RTCIceCandidateInit> {
    let candidate = CandidateHostConfig {
        base_config: CandidateConfig {
            network: "udp".to_owned(),
            address: addr.ip().to_string(),
            port: addr.port(),
            component: 1,
            ..Default::default()
        },
        ..Default::default()
    }
    .new_candidate_host()?;
    Ok(RTCIceCandidate::from(&candidate).to_json()?)
}

/// The handshake messages in the clear in `datagram` (DTLSPlaintext records of epoch 0, RFC
/// 6347 section 4.1, RFC 9147 section 4): their type, `message_seq`, and the random of a
/// ServerHello whose first fragment it is.
fn plaintext_handshake_messages(datagram: &[u8]) -> Vec<(u8, u16, Option<[u8; 32]>)> {
    let mut messages = vec![];
    let mut rest = datagram;
    while rest.len() >= 13 && (20..=26).contains(&rest[0]) && rest[1] == 0xfe {
        let length = usize::from(u16::from_be_bytes([rest[11], rest[12]]));
        let Some(record) = rest.get(13..13 + length) else {
            break;
        };
        let epoch_zero = rest[3] == 0 && rest[4] == 0;
        if rest[0] == 22 && epoch_zero {
            let mut fragments = record;
            while fragments.len() >= 12 {
                let u24 = |b: &[u8]| {
                    (usize::from(b[0]) << 16) | (usize::from(b[1]) << 8) | usize::from(b[2])
                };
                let kind = fragments[0];
                let seq = u16::from_be_bytes([fragments[4], fragments[5]]);
                let offset = u24(&fragments[6..9]);
                let size = u24(&fragments[9..12]);
                let Some(body) = fragments.get(12..12 + size) else {
                    break;
                };
                // ServerHello: legacy_version (2 bytes), then the random.
                let random = (kind == 2 && offset == 0)
                    .then(|| body.get(2..34))
                    .flatten()
                    .and_then(|r| <[u8; 32]>::try_from(r).ok());
                messages.push((kind, seq, random));
                fragments = &fragments[12 + size..];
            }
        }
        rest = &rest[13 + length..];
    }
    messages
}

struct Peer {
    pc: RTCPeerConnection,
    addr: SocketAddr,
    /// The `message_seq` of every ClientHello this peer sent.
    client_hello_seqs: BTreeSet<u16>,
    /// When it sent its first ClientHello.
    first_client_hello_at: Option<Instant>,
    /// HelloVerifyRequests it sent (DTLS 1.2).
    hello_verify_requests: usize,
    /// HelloRetryRequests it sent (DTLS 1.3).
    hello_retry_requests: usize,
    /// When its DTLS transport became `connected`.
    dtls_connected_at: Option<Instant>,
}

struct World {
    peers: [Peer; 2],
    now: Instant,
    in_flight: Vec<(Instant, usize, SocketAddr, SocketAddr, bytes::BytesMut)>,
}

impl World {
    /// The offerer (the DTLS server) with `server`, the answerer (the DTLS client) with
    /// `client`.
    fn new(server: SettingEngineBuilder, client: SettingEngineBuilder) -> Result<Self> {
        let now = Instant::now();
        let peer = |settings: SettingEngineBuilder, addr: &str| -> Result<Peer> {
            Ok(Peer {
                pc: RTCPeerConnectionBuilder::new()
                    .with_setting_engine(settings.build())
                    .build(now)?,
                addr: addr.parse()?,
                client_hello_seqs: BTreeSet::new(),
                first_client_hello_at: None,
                hello_verify_requests: 0,
                hello_retry_requests: 0,
                dtls_connected_at: None,
            })
        };
        let mut world = Self {
            peers: [
                peer(server, "10.0.0.1:5000")?,
                peer(client, "10.0.0.2:5000")?,
            ],
            now,
            in_flight: Vec::new(),
        };
        let [offerer, answerer] = &mut world.peers;
        offerer.pc.create_data_channel("d", None)?;
        let offer = offerer.pc.create_offer(None)?;
        offerer.pc.set_local_description(now, offer.clone())?;
        answerer.pc.set_remote_description(now, offer)?;
        let answer = answerer.pc.create_answer(None)?;
        answerer.pc.set_local_description(now, answer.clone())?;
        offerer
            .pc
            .set_remote_description(now, RTCSessionDescription::answer(answer.sdp)?)?;
        for (from, to) in [(0, 1), (1, 0)] {
            let candidate = host(world.peers[from].addr)?;
            world.peers[from]
                .pc
                .add_local_candidate(candidate.clone())?;
            world.peers[to].pc.add_remote_candidate(candidate)?;
        }
        Ok(world)
    }

    fn drain(&mut self) {
        let now = self.now;
        let addrs: Vec<SocketAddr> = self.peers.iter().map(|p| p.addr).collect();
        for peer in self.peers.iter_mut() {
            while let Some(datagram) = peer.pc.poll_write() {
                for (kind, seq, random) in plaintext_handshake_messages(&datagram.message) {
                    match kind {
                        1 => {
                            peer.client_hello_seqs.insert(seq);
                            peer.first_client_hello_at.get_or_insert(now);
                        }
                        3 => peer.hello_verify_requests += 1,
                        2 if random == Some(HELLO_RETRY_REQUEST_RANDOM) => {
                            peer.hello_retry_requests += 1
                        }
                        _ => {}
                    }
                }
                let to = addrs
                    .iter()
                    .position(|a| *a == datagram.transport.peer_addr)
                    .unwrap_or(usize::MAX);
                self.in_flight.push((
                    now + LATENCY,
                    to,
                    datagram.transport.peer_addr,
                    datagram.transport.local_addr,
                    datagram.message,
                ));
            }
            while let Some(event) = peer.pc.poll_event() {
                if let RTCPeerConnectionEvent::OnDtlsTransportStateChange(
                    RTCDtlsTransportState::Connected,
                ) = event
                {
                    peer.dtls_connected_at.get_or_insert(now);
                }
            }
            while peer.pc.poll_read().is_some() {}
        }
    }

    /// Runs until both DTLS transports are connected, or `limit` has passed.
    fn run(&mut self, limit: Duration) -> Result<()> {
        let end = self.now + limit;
        let mut iterations = 0u32;
        while self.now < end {
            iterations += 1;
            if iterations > 200_000 {
                bail!("the peers never stop asking for the current instant");
            }
            self.drain();
            if self.peers.iter().all(|p| p.dtls_connected_at.is_some()) {
                return Ok(());
            }
            let timeouts: Vec<Option<Instant>> =
                self.peers.iter_mut().map(|p| p.pc.poll_timeout()).collect();
            let arrival = self.in_flight.iter().map(|(at, ..)| *at).min();
            let next = timeouts
                .iter()
                .flatten()
                .copied()
                .chain(arrival)
                .min()
                .unwrap_or(end)
                .min(end);
            self.now = self.now.max(next);
            let now = self.now;
            let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.in_flight)
                .into_iter()
                .partition(|(at, ..)| *at <= now);
            self.in_flight = later;
            for (_, to, destination, source, message) in due {
                let Some(peer) = self.peers.get_mut(to) else {
                    continue;
                };
                let _ = peer.pc.handle_read(TaggedBytesMut {
                    now,
                    transport: TransportContext {
                        local_addr: destination,
                        peer_addr: source,
                        ecn: None,
                        transport_protocol: TransportProtocol::UDP,
                    },
                    message,
                });
            }
            for (peer, timeout) in self.peers.iter_mut().zip(timeouts) {
                if timeout.is_some_and(|at| at <= now) {
                    peer.pc.handle_timeout(now)?;
                }
            }
        }
        bail!(
            "not connected within {limit:?}: server {:?}, client {:?}",
            self.peers[0].dtls_connected_at,
            self.peers[1].dtls_connected_at
        )
    }
}

/// What one handshake did: the ClientHellos the client sent (their `message_seq`), the
/// cookie messages the server sent, and the whole round trips from the client's first
/// ClientHello to the client's `connected`.
#[derive(Debug, PartialEq, Eq)]
struct Handshake {
    client_hellos: Vec<u16>,
    hello_verify_requests: usize,
    hello_retry_requests: usize,
    round_trips: u32,
}

fn handshake(server: SettingEngineBuilder, client: SettingEngineBuilder) -> Result<Handshake> {
    let mut world = World::new(server, client)?;
    world.run(Duration::from_secs(10))?;
    let [server, client] = &world.peers;
    let (Some(hello), Some(connected)) = (client.first_client_hello_at, client.dtls_connected_at)
    else {
        bail!("the client sent no ClientHello or never connected");
    };
    let elapsed = connected.duration_since(hello);
    println!(
        "ClientHellos {:?}, client connected {elapsed:?} after its first ClientHello",
        client.client_hello_seqs
    );
    Ok(Handshake {
        client_hellos: client.client_hello_seqs.iter().copied().collect(),
        hello_verify_requests: server.hello_verify_requests,
        hello_retry_requests: server.hello_retry_requests,
        round_trips: (elapsed.as_micros() / ROUND_TRIP.as_micros()) as u32,
    })
}

fn dtls12(settings: SettingEngineBuilder) -> SettingEngineBuilder {
    settings.with_dtls_cipher_suites(vec![CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_128_Gcm_Sha256])
}

/// By default the server answers the first ClientHello: one ClientHello, no
/// HelloRetryRequest (DTLS 1.3) or HelloVerifyRequest (DTLS 1.2), and the client is
/// connected one round trip after its ClientHello under DTLS 1.3, two under DTLS 1.2.
#[test]
fn by_default_the_dtls_server_answers_the_first_client_hello() -> Result<()> {
    let dtls13 = handshake(SettingEngineBuilder::new(), SettingEngineBuilder::new())?;
    assert_eq!(
        dtls13,
        Handshake {
            client_hellos: vec![0],
            hello_verify_requests: 0,
            hello_retry_requests: 0,
            round_trips: 1,
        },
        "DTLS 1.3"
    );
    let dtls12 = handshake(
        dtls12(SettingEngineBuilder::new()),
        dtls12(SettingEngineBuilder::new()),
    )?;
    assert_eq!(
        dtls12,
        Handshake {
            client_hellos: vec![0],
            hello_verify_requests: 0,
            hello_retry_requests: 0,
            round_trips: 2,
        },
        "DTLS 1.2"
    );
    Ok(())
}

/// With `with_dtls_cookie_exchange(true)`, and under the `StrictRfc` profile, the server runs
/// the exchange (RFC 9147 section 5.1, RFC 6347 section 4.2.1): a second ClientHello after a
/// HelloRetryRequest or a HelloVerifyRequest, one round trip more.
#[test]
fn with_the_cookie_exchange_the_handshake_takes_a_round_trip_more() -> Result<()> {
    for (name, server) in [
        (
            "setting",
            SettingEngineBuilder::new().with_dtls_cookie_exchange(true),
        ),
        (
            "StrictRfc",
            SettingEngineBuilder::new().with_behaviour_profile(BehaviourProfile::StrictRfc),
        ),
    ] {
        let dtls13 = handshake(server, SettingEngineBuilder::new())?;
        assert_eq!(
            dtls13,
            Handshake {
                client_hellos: vec![0, 1],
                hello_verify_requests: 0,
                hello_retry_requests: 1,
                round_trips: 2,
            },
            "{name}, DTLS 1.3"
        );
    }
    let dtls12 = handshake(
        dtls12(SettingEngineBuilder::new().with_dtls_cookie_exchange(true)),
        dtls12(SettingEngineBuilder::new()),
    )?;
    assert_eq!(
        dtls12,
        Handshake {
            client_hellos: vec![0, 1],
            hello_verify_requests: 1,
            hello_retry_requests: 0,
            round_trips: 3,
        },
        "DTLS 1.2"
    );
    Ok(())
}
