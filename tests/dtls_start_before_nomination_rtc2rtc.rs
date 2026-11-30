//! The DTLS client starts its handshake on the first valid candidate pair, before the
//! controlling agent nominates one, and the handshake follows ICE to a better pair. Two `rtci`
//! peer connections in virtual time, a fixed one-way delay; the answerer is the DTLS client
//! (the answer takes `active`, RFC 8842 section 5.3) and the controlled ICE agent.
//!
//! RFC 8445 section 12.1: "An ICE agent MAY send data on any valid pair before selected pairs
//! have been produced for the data stream." RFC 8842 section 6: "the ICE connectivity checks
//! are performed before the DTLS handshake begins", which a valid pair is (a check of this
//! agent was answered). RFC 8835 section 3.4: "all ICE candidate pairs associated with a
//! single component are part of the same DTLS association. Thus, there will only be one DTLS
//! handshake, even if there are multiple valid candidate pairs." libwebrtc starts DTLS when its
//! ICE transport is writable, which is when the best writable connection, nominated or not,
//! had a check answered (`p2p/dtls/dtls_transport.cc` `OnWritableState` -> `MaybeStartDtls`).
//!
//! The controlling agent nominates only after a wait for better candidates (here set on the
//! host candidates, `with_host_acceptance_min_wait`; by default 500 ms for a server-reflexive
//! pair and 2 s for a relayed one). Before, the client's handshake started on the nomination
//! and waited that long.

use anyhow::{Result, bail};
use rtci::peer_connection::RTCPeerConnection;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtci::peer_connection::event::RTCPeerConnectionEvent;
use rtci::peer_connection::sdp::RTCSessionDescription;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCDtlsTransportState, RTCIceCandidate,
    RTCIceCandidateInit,
};
use rtci::sansio::Protocol;
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// One way across the in-memory network.
const LATENCY: Duration = Duration::from_millis(25);

fn host(addr: SocketAddr, priority: u32) -> Result<RTCIceCandidateInit> {
    let candidate = CandidateHostConfig {
        base_config: CandidateConfig {
            network: "udp".to_owned(),
            address: addr.ip().to_string(),
            port: addr.port(),
            component: 1,
            priority,
            ..Default::default()
        },
        ..Default::default()
    }
    .new_candidate_host()?;
    Ok(RTCIceCandidate::from(&candidate).to_json()?)
}

/// STUN (RFC 7983: first byte 0 to 3); everything else these peers send is DTLS.
fn is_stun(datagram: &[u8]) -> bool {
    datagram.first().is_some_and(|b| *b <= 3)
}

/// The `message_seq` of the ClientHello whose first fragment `datagram` starts with
/// (DTLSPlaintext, content type 22, epoch 0, handshake type 1 at offset 13).
fn client_hello_seq(datagram: &[u8]) -> Option<u16> {
    (datagram.len() > 25 && datagram[0] == 22 && datagram[3..5] == [0, 0] && datagram[13] == 1)
        .then(|| u16::from_be_bytes([datagram[17], datagram[18]]))
}

struct Peer {
    pc: RTCPeerConnection,
    addrs: Vec<SocketAddr>,
    /// Every ClientHello it sent: when, from which local address, its `message_seq`.
    client_hellos: Vec<(Instant, SocketAddr, u16)>,
    /// When the application drained its first `OnSelectedCandidatePairChange`.
    selected_at: Option<Instant>,
    /// When its DTLS transport became `connected`.
    dtls_connected_at: Option<Instant>,
    /// When it was handed its first STUN Binding success response: a check of its was
    /// answered (RFC 8489 section 5: message type 0x0101).
    first_check_answered_at: Option<Instant>,
}

/// Whether the network drops a datagram, at `now`, from `from` to `to`.
type Loss = Box<dyn Fn(Instant, SocketAddr, SocketAddr, &[u8]) -> bool>;

struct World {
    peers: [Peer; 2],
    start: Instant,
    now: Instant,
    in_flight: Vec<(Instant, usize, SocketAddr, SocketAddr, bytes::BytesMut)>,
    drop: Loss,
}

impl World {
    /// The offerer (controlling, the DTLS server) with `server` and one host candidate; the
    /// answerer (controlled, the DTLS client) with `client` and a host candidate at each of
    /// `client_addrs`, of the priorities given.
    fn new(
        server: SettingEngineBuilder,
        client: SettingEngineBuilder,
        client_addrs: &[(&str, u32)],
        drop: Loss,
    ) -> Result<Self> {
        let now = Instant::now();
        let peer = |settings: SettingEngineBuilder, addrs: Vec<SocketAddr>| -> Result<Peer> {
            Ok(Peer {
                pc: RTCPeerConnectionBuilder::new()
                    .with_setting_engine(settings.build())
                    .build(now)?,
                addrs,
                client_hellos: Vec::new(),
                selected_at: None,
                dtls_connected_at: None,
                first_check_answered_at: None,
            })
        };
        let mut world = Self {
            peers: [
                peer(server, vec!["10.0.0.1:5000".parse()?])?,
                peer(
                    client,
                    client_addrs
                        .iter()
                        .map(|(a, _)| a.parse())
                        .collect::<std::result::Result<_, _>>()?,
                )?,
            ],
            start: now,
            now,
            in_flight: Vec::new(),
            drop,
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
        let server_candidate = host(world.peers[0].addrs[0], 0)?;
        world.peers[0]
            .pc
            .add_local_candidate(server_candidate.clone())?;
        world.peers[1].pc.add_remote_candidate(server_candidate)?;
        for (addr, priority) in client_addrs {
            let candidate = host(addr.parse()?, *priority)?;
            world.peers[1].pc.add_local_candidate(candidate.clone())?;
            world.peers[0].pc.add_remote_candidate(candidate)?;
        }
        Ok(world)
    }

    fn drain(&mut self) {
        let now = self.now;
        let addrs: Vec<Vec<SocketAddr>> = self.peers.iter().map(|p| p.addrs.clone()).collect();
        for peer in self.peers.iter_mut() {
            while let Some(datagram) = peer.pc.poll_write() {
                let (from, to) = (datagram.transport.local_addr, datagram.transport.peer_addr);
                if let Some(seq) = client_hello_seq(&datagram.message) {
                    peer.client_hellos.push((now, from, seq));
                }
                if (self.drop)(now, from, to, &datagram.message) {
                    continue;
                }
                let index = addrs
                    .iter()
                    .position(|a| a.contains(&to))
                    .unwrap_or(usize::MAX);
                self.in_flight
                    .push((now + LATENCY, index, to, from, datagram.message));
            }
            while let Some(event) = peer.pc.poll_event() {
                match event {
                    RTCPeerConnectionEvent::OnSelectedCandidatePairChange(_) => {
                        peer.selected_at.get_or_insert(now);
                    }
                    RTCPeerConnectionEvent::OnDtlsTransportStateChange(
                        RTCDtlsTransportState::Connected,
                    ) => {
                        peer.dtls_connected_at.get_or_insert(now);
                    }
                    _ => {}
                }
            }
            while peer.pc.poll_read().is_some() {}
        }
    }

    /// Runs until both DTLS transports are connected and the client has a selected pair, or
    /// `limit` has passed.
    fn run(&mut self, limit: Duration) -> Result<()> {
        let end = self.now + limit;
        let mut iterations = 0u32;
        while self.now < end {
            iterations += 1;
            if iterations > 400_000 {
                bail!("the peers never stop asking for the current instant");
            }
            self.drain();
            if self.peers.iter().all(|p| p.dtls_connected_at.is_some())
                && self.peers[1].selected_at.is_some()
            {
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
                if message.starts_with(&[0x01, 0x01]) {
                    peer.first_check_answered_at.get_or_insert(now);
                }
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
            "not done within {limit:?}: DTLS connected {:?} / {:?}, client selected {:?}",
            self.peers[0].dtls_connected_at,
            self.peers[1].dtls_connected_at,
            self.peers[1].selected_at
        )
    }

    fn since_start(&self, at: Option<Instant>) -> Result<Duration> {
        match at {
            Some(at) => Ok(at.duration_since(self.start)),
            None => bail!("not reached"),
        }
    }
}

/// How long the controlling agent waits for better host candidates before it nominates.
const NOMINATION_WAIT: Duration = Duration::from_secs(1);

/// The times, from the start, of one run with a delayed nomination: the client's first
/// ClientHello, the client's selected pair, the client's and the server's DTLS `connected`.
#[derive(Debug)]
struct Timeline {
    check_answered: Duration,
    client_hello: Duration,
    selected: Duration,
    client_connected: Duration,
    server_connected: Duration,
}

fn with_delayed_nomination(before_nomination: bool) -> Result<Timeline> {
    let settings = || {
        SettingEngineBuilder::new()
            .with_host_acceptance_min_wait(Some(NOMINATION_WAIT))
            .with_ice_data_before_nomination(before_nomination)
    };
    let mut world = World::new(
        settings(),
        settings(),
        &[("10.0.0.2:5000", 0)],
        Box::new(|_, _, _, _| false),
    )?;
    world.run(Duration::from_secs(10))?;
    let [server, client] = &world.peers;
    let timeline = Timeline {
        check_answered: world.since_start(client.first_check_answered_at)?,
        client_hello: world.since_start(client.client_hellos.first().map(|(at, ..)| *at))?,
        selected: world.since_start(client.selected_at)?,
        client_connected: world.since_start(client.dtls_connected_at)?,
        server_connected: world.since_start(server.dtls_connected_at)?,
    };
    println!("data before nomination {before_nomination}: {timeline:?}");
    Ok(timeline)
}

/// With a nomination delayed by the controlling agent's wait for better candidates, the
/// handshake runs on the valid pair meanwhile and is complete on both sides before the
/// nomination; waiting for the selected pair (`with_ice_data_before_nomination(false)`) it
/// starts with the nomination, close to the whole wait later.
#[test]
fn the_handshake_completes_before_a_delayed_nomination() -> Result<()> {
    let early = with_delayed_nomination(true)?;
    // RFC 8842 section 6: "the ICE connectivity checks are performed before the DTLS handshake
    // begins": the ClientHello leaves no earlier than the answer to the client's first check.
    assert!(
        early.check_answered <= early.client_hello,
        "the ClientHello waits for a check to be answered: {early:?}"
    );
    assert!(
        early.client_hello < early.selected,
        "the ClientHello leaves before the selection: {early:?}"
    );
    assert!(
        early.client_connected < early.selected && early.server_connected < early.selected,
        "both sides are connected before the selection: {early:?}"
    );
    let late = with_delayed_nomination(false)?;
    assert!(
        late.client_hello >= late.selected,
        "without data before nomination the ClientHello waits for the selection: {late:?}"
    );
    let earlier = late.client_connected.saturating_sub(early.client_connected);
    println!(
        "client connected {earlier:?} earlier ({:?} against {:?}); server {:?} against {:?}",
        early.client_connected,
        late.client_connected,
        early.server_connected,
        late.server_connected
    );
    assert!(
        earlier >= NOMINATION_WAIT - LATENCY * 4,
        "the client is connected about the nomination wait earlier: {early:?} against {late:?}"
    );
    Ok(())
}

/// The client's handshake starts on the first valid pair (its candidate A); a better pair (its
/// candidate B, of a higher priority, which the network carries only from 300 ms on) becomes
/// valid while the handshake is in flight, and the handshake goes on there: the ClientHello is
/// sent again on B, and both sides are connected, before the delayed nomination. Every DTLS
/// datagram on A is lost, so the handshake can only complete on B.
#[test]
fn a_handshake_in_flight_moves_to_a_better_pair() -> Result<()> {
    let a: SocketAddr = "10.0.0.2:5000".parse()?;
    let b: SocketAddr = "10.0.0.3:5000".parse()?;
    let unblocked = Duration::from_millis(300);
    let start = std::rc::Rc::new(std::cell::Cell::new(None::<Instant>));
    let first = start.clone();
    let drop: Loss = Box::new(move |now, from, to, datagram| {
        let start = first.get().unwrap_or(now);
        let on = |addr| from == addr || to == addr;
        (on(b) && now.duration_since(start) < unblocked) || (on(a) && !is_stun(datagram))
    });
    let mut world = World::new(
        SettingEngineBuilder::new().with_host_acceptance_min_wait(Some(Duration::from_secs(5))),
        SettingEngineBuilder::new(),
        &[("10.0.0.2:5000", 1_000_000), ("10.0.0.3:5000", 2_000_000)],
        drop,
    )?;
    start.set(Some(world.start));
    world.run(Duration::from_secs(10))?;
    let [server, client] = &world.peers;
    println!("client hellos {:?}", client.client_hellos);
    let (first_at, first_from, first_seq) = *client
        .client_hellos
        .first()
        .ok_or_else(|| anyhow::anyhow!("no ClientHello"))?;
    assert_eq!(
        (first_from, first_seq),
        (a, 0),
        "the handshake starts on the first valid pair"
    );
    let on_b = client
        .client_hellos
        .iter()
        .find(|(at, from, seq)| *at > first_at && *from == b && *seq == 0)
        .ok_or_else(|| anyhow::anyhow!("no ClientHello sent again on B"))?;
    let (Some(selected), Some(client_connected), Some(server_connected)) = (
        client.selected_at,
        client.dtls_connected_at,
        server.dtls_connected_at,
    ) else {
        bail!("not connected");
    };
    assert!(
        on_b.0 < client_connected && client_connected < selected && server_connected < selected,
        "the same handshake completes on B before the nomination: ClientHello on B at {:?}, \
         client connected {:?}, server connected {:?}, selected {:?}",
        on_b.0.duration_since(world.start),
        client_connected.duration_since(world.start),
        server_connected.duration_since(world.start),
        selected.duration_since(world.start)
    );
    Ok(())
}
