//! The event log and plaintext capture over a whole call between two `rtci` peer connections in
//! virtual time (docs/observability.md): a VP8 stream and a data channel message.
//!
//! The capturing peer hands out the RTP it decrypted and the SCTP packets DTLS carried, with
//! the payload the other side wrote, while no datagram on the wire holds that payload in the
//! clear. The event log holds the connection's lifecycle (ICE, DTLS, SCTP, the selected pair,
//! the descriptions) in time order, and survives its encoding.

use anyhow::{Result, bail};
use bytes::Bytes;
use rtci::data_channel::RTCDataChannelId;
use rtci::interceptor::Registry;
use rtci::media_stream::MediaStreamTrack;
use rtci::observability::{
    RTCCaptureDirection, RTCCapturedKind, RTCCapturedPacket, RTCEventLogEvent,
    RTCEventLogPairChange, RTCEventLogReader, RTCEventLogRecord, encode_event_log_header,
};
use rtci::peer_connection::configuration::RTCConfigurationBuilder;
use rtci::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::sdp::RTCSdpType;
use rtci::peer_connection::state::{RTCIceConnectionState, RTCPeerConnectionState};
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCDtlsTransportState, RTCIceCandidate,
    RTCIceCandidateInit, RTCIceCandidateType, RTCIceProtocol, RTCSctpTransportState,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtp::header::Header;
use rtci::rtp_transceiver::RTCRtpSenderId;
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtci::sansio::Protocol;
use rtci::shared::marshal::Unmarshal;
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const CONNECT_WITHIN: Duration = Duration::from_secs(10);
const VP8_PT: u8 = 96;
const MEDIA_SSRC: u32 = 0x0b5e_7a11;
const MESSAGE: &str = "a data channel message the capture shows in the clear";
const CAPACITY: usize = 100_000;

struct Peer {
    pc: RTCPeerConnection,
    addr: SocketAddr,
    connected: bool,
    states: Vec<RTCPeerConnectionState>,
    opened: Vec<RTCDataChannelId>,
    received_text: Vec<String>,
    captured: Vec<RTCCapturedPacket>,
    log: Vec<RTCEventLogRecord>,
}

impl Peer {
    fn new(addr: &str, start: Instant) -> Result<Self> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: vp8(),
                payload_type: VP8_PT,
            },
            RtpCodecKind::Video,
        )?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
        let pc = RTCPeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build(start)?;
        Ok(Self {
            pc,
            addr: addr.parse()?,
            connected: false,
            states: Vec::new(),
            opened: Vec::new(),
            received_text: Vec::new(),
            captured: Vec::new(),
            log: Vec::new(),
        })
    }

    fn candidate(&self) -> Result<RTCIceCandidateInit> {
        let candidate = CandidateHostConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: self.addr.ip().to_string(),
                port: self.addr.port(),
                component: 1,
                ..Default::default()
            },
            ..Default::default()
        }
        .new_candidate_host()?;
        Ok(RTCIceCandidate::from(&candidate).to_json()?)
    }

    fn captured(&self, direction: RTCCaptureDirection, kind: RTCCapturedKind) -> Vec<&Bytes> {
        self.captured
            .iter()
            .filter(|p| p.direction == direction && p.kind == kind)
            .map(|p| &p.data)
            .collect()
    }
}

fn vp8() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_VP8.to_owned(),
        clock_rate: 90000,
        channels: 0,
        sdp_fmtp_line: String::new(),
        rtcp_feedback: vec![],
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

struct World {
    peers: [Peer; 2],
    start: Instant,
    now: Instant,
    /// Every datagram that crossed the wire.
    wire: Vec<Bytes>,
}

impl World {
    fn pump(&mut self) -> Result<()> {
        loop {
            let mut in_flight = Vec::new();
            for peer in self.peers.iter_mut() {
                while let Some(msg) = peer.pc.poll_write() {
                    in_flight.push((
                        msg.transport.local_addr,
                        msg.transport.peer_addr,
                        msg.message,
                    ));
                }
            }
            if in_flight.is_empty() {
                break;
            }
            for (from, to, data) in in_flight {
                self.wire.push(Bytes::copy_from_slice(&data));
                let Some(peer) = self.peers.iter_mut().find(|p| p.addr == to) else {
                    continue;
                };
                let _ = peer.pc.handle_read(TaggedBytesMut {
                    now: self.now,
                    transport: TransportContext {
                        local_addr: to,
                        peer_addr: from,
                        ecn: None,
                        transport_protocol: TransportProtocol::UDP,
                    },
                    message: data,
                });
            }
        }
        for peer in self.peers.iter_mut() {
            while let Some(event) = peer.pc.poll_event() {
                match event {
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                        if state == RTCPeerConnectionState::Failed {
                            bail!("a peer's connection failed: {:?}", peer.states);
                        }
                        peer.connected = state == RTCPeerConnectionState::Connected;
                        peer.states.push(state);
                    }
                    RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) => {
                        peer.opened.push(id)
                    }
                    _ => {}
                }
            }
            while let Some(message) = peer.pc.poll_read() {
                if let RTCMessage::DataChannelMessage(_, message) = message.message
                    && message.is_string
                {
                    peer.received_text
                        .push(String::from_utf8_lossy(&message.data).into_owned());
                }
            }
            peer.captured
                .extend(std::iter::from_fn(|| peer.pc.poll_plaintext_capture()));
            peer.log
                .extend(std::iter::from_fn(|| peer.pc.poll_event_log()));
        }
        Ok(())
    }

    fn run_until(&mut self, until: Instant) -> Result<()> {
        while self.now < until {
            let mut next = until;
            for peer in self.peers.iter_mut() {
                if let Some(deadline) = peer.pc.poll_timeout() {
                    next = next.min(deadline);
                }
            }
            self.now = next.max(self.now + Duration::from_millis(1)).min(until);
            for peer in self.peers.iter_mut() {
                peer.pc.handle_timeout(self.now)?;
            }
            self.pump()?;
        }
        Ok(())
    }

    /// Two connected peers, the first sending one VP8 stream and having opened a data channel;
    /// the second with the event log and capture on from the start, the first with capture
    /// only.
    fn connected() -> Result<(Self, RTCRtpSenderId, RTCDataChannelId)> {
        let start = Instant::now();
        let mut world = World {
            peers: [
                Peer::new("10.0.0.1:5000", start)?,
                Peer::new("10.0.0.2:5000", start)?,
            ],
            start,
            now: start,
            wire: Vec::new(),
        };
        world.peers[0].pc.enable_plaintext_capture(CAPACITY);
        world.peers[1].pc.enable_plaintext_capture(CAPACITY);
        world.peers[1].pc.enable_event_log(start, CAPACITY);
        let sender = world.peers[0].pc.add_track(MediaStreamTrack::new(
            "call".to_owned(),
            "video".to_owned(),
            "video".to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(MEDIA_SSRC),
                    ..Default::default()
                },
                codec: vp8(),
                ..Default::default()
            }],
        ))?;
        let channel = world.peers[0].pc.create_data_channel("obs", None)?.id();
        let now = world.now;
        let offer = world.peers[0].pc.create_offer(None)?;
        world.peers[0]
            .pc
            .set_local_description(now, offer.clone())?;
        world.peers[1].pc.set_remote_description(now, offer)?;
        let answer = world.peers[1].pc.create_answer(None)?;
        world.peers[1]
            .pc
            .set_local_description(now, answer.clone())?;
        world.peers[0].pc.set_remote_description(now, answer)?;
        for i in 0..2 {
            let candidate = world.peers[i].candidate()?;
            world.peers[i].pc.add_local_candidate(candidate.clone())?;
            world.peers[1 - i].pc.add_remote_candidate(candidate)?;
        }
        while !(world.peers.iter().all(|p| p.connected) && world.peers[0].opened.contains(&channel))
        {
            if world.now.duration_since(start) >= CONNECT_WITHIN {
                bail!("not connected: {:?}", world.peers[0].states);
            }
            let next = world.now + Duration::from_millis(10);
            world.run_until(next)?;
        }
        Ok((world, sender, channel))
    }

    /// The payload of the one-packet VP8 frame with sequence number `seq`.
    fn payload(seq: u16) -> Bytes {
        let mut payload = vec![0x10u8];
        payload.extend((0..300u16).map(|i| (i as u8) ^ (seq as u8) ^ 0x5a));
        Bytes::from(payload)
    }

    fn write(&mut self, sender: RTCRtpSenderId, seq: u16) -> Result<()> {
        let now = self.now;
        let mut rtp_sender = self.peers[0].pc.rtp_sender(sender).expect("sender");
        rtp_sender.write_rtp(
            now,
            rtci::rtp::Packet {
                header: Header {
                    version: 2,
                    payload_type: VP8_PT,
                    sequence_number: seq,
                    timestamp: u32::from(seq) * 3000,
                    ssrc: MEDIA_SSRC,
                    marker: true,
                    ..Default::default()
                },
                payload: Self::payload(seq),
            },
        )?;
        self.pump()
    }
}

#[test]
fn a_call_is_captured_in_the_clear_and_logged() -> Result<()> {
    let (mut world, sender, channel) = World::connected()?;
    let now = world.now;
    world.peers[0]
        .pc
        .data_channel(channel)
        .expect("the channel is open")
        .send_text(now, MESSAGE)?;
    world.pump()?;
    for seq in 100..110u16 {
        world.write(sender, seq)?;
        let next = world.now + Duration::from_millis(33);
        world.run_until(next)?;
    }
    let until = world.now + Duration::from_secs(3);
    world.run_until(until)?;

    assert!(
        world.peers[1].received_text.iter().any(|t| t == MESSAGE),
        "the message arrived"
    );
    for peer in &world.peers {
        assert_eq!(peer.pc.plaintext_capture_dropped(), 0);
    }
    let [sending, receiving] = &world.peers;

    // RTP: what the receiver decrypted, and what the sender had before encrypting, hold the
    // payload written; no datagram on the wire does.
    for seq in 100..110u16 {
        let payload = World::payload(seq);
        let of_seq = |data: &&Bytes| {
            Header::unmarshal(&mut &data[..])
                .is_ok_and(|h| h.ssrc == MEDIA_SSRC && h.sequence_number == seq)
        };
        let inbound = receiving.captured(RTCCaptureDirection::Inbound, RTCCapturedKind::Rtp);
        let packet = inbound
            .into_iter()
            .find(of_seq)
            .unwrap_or_else(|| panic!("the receiver captured packet {seq}"));
        assert!(packet.ends_with(&payload), "packet {seq} in the clear");
        let outbound = sending.captured(RTCCaptureDirection::Outbound, RTCCapturedKind::Rtp);
        let packet = outbound
            .into_iter()
            .find(of_seq)
            .unwrap_or_else(|| panic!("the sender captured packet {seq}"));
        assert!(packet.ends_with(&payload), "packet {seq} in the clear");
        assert!(
            !world.wire.iter().any(|d| contains(d, &payload[1..])),
            "packet {seq}'s payload is not on the wire in the clear"
        );
    }

    // RTCP both ways: reports and feedback, version 2, a payload type of RTCP.
    for (peer, direction) in [
        (receiving, RTCCaptureDirection::Outbound),
        (sending, RTCCaptureDirection::Inbound),
    ] {
        let rtcp = peer.captured(direction, RTCCapturedKind::Rtcp);
        assert!(!rtcp.is_empty(), "{direction:?} RTCP captured");
        for packet in rtcp {
            assert_eq!(packet[0] >> 6, 2);
            assert!(
                (192..=223).contains(&packet[1]),
                "RTCP packet type {}",
                packet[1]
            );
        }
    }

    // SCTP: the message is in a DATA chunk of a packet of the association's ports (5000), on
    // both sides; never on the wire in the clear.
    for (peer, direction) in [
        (sending, RTCCaptureDirection::Outbound),
        (receiving, RTCCaptureDirection::Inbound),
    ] {
        let sctp = peer.captured(direction, RTCCapturedKind::Sctp);
        assert!(
            sctp.iter()
                .all(|p| p.len() >= 12 && p[0..4] == [0x13, 0x88, 0x13, 0x88]),
            "SCTP common headers with ports 5000"
        );
        assert!(
            sctp.iter().any(|p| contains(p, MESSAGE.as_bytes())),
            "{direction:?} SCTP holds the message"
        );
    }
    assert!(
        !world.wire.iter().any(|d| contains(d, MESSAGE.as_bytes())),
        "the message is not on the wire in the clear"
    );

    // The 5-tuple: an inbound packet's own (RTP and RTCP past SRTP, SCTP past DTLS, on both
    // sides), an outbound one's the selected pair.
    for (peer, other) in [(receiving, sending), (sending, receiving)] {
        let inbound: Vec<_> = peer
            .captured
            .iter()
            .filter(|p| p.direction == RTCCaptureDirection::Inbound)
            .collect();
        assert!(inbound.iter().any(|p| p.kind == RTCCapturedKind::Sctp));
        for packet in inbound {
            assert_eq!(
                (
                    packet.transport.local_addr,
                    packet.transport.peer_addr,
                    packet.transport.transport_protocol
                ),
                (peer.addr, other.addr, TransportProtocol::UDP),
                "inbound {:?}",
                packet.kind
            );
        }
    }
    assert!(
        receiving
            .captured
            .iter()
            .any(|p| p.direction == RTCCaptureDirection::Inbound && p.kind == RTCCapturedKind::Rtp),
        "an inbound RTP packet"
    );
    let outbound = sending
        .captured
        .iter()
        .find(|p| p.direction == RTCCaptureDirection::Outbound && p.kind == RTCCapturedKind::Rtp)
        .expect("an outbound packet");
    assert_eq!(
        (outbound.transport.local_addr, outbound.transport.peer_addr),
        (sending.addr, receiving.addr)
    );

    // The event log: the lifecycle, in time order, at instants of the virtual clock.
    let log = &receiving.log;
    let has = |event: &RTCEventLogEvent| log.iter().any(|r| &r.event == event);
    assert!(has(&RTCEventLogEvent::Description {
        local: false,
        sdp_type: RTCSdpType::Offer,
        error: None,
    }));
    assert!(has(&RTCEventLogEvent::Description {
        local: true,
        sdp_type: RTCSdpType::Answer,
        error: None,
    }));
    assert!(has(&RTCEventLogEvent::IceConnectionState(
        RTCIceConnectionState::Connected
    )));
    assert!(has(&RTCEventLogEvent::PeerConnectionState(
        RTCPeerConnectionState::Connected
    )));
    assert!(has(&RTCEventLogEvent::SctpTransportState(
        RTCSctpTransportState::Connected
    )));
    assert!(log.iter().any(|r| matches!(
        r.event,
        RTCEventLogEvent::DtlsTransportState {
            state: RTCDtlsTransportState::Connected,
            ..
        }
    )));
    let selected = log
        .iter()
        .find_map(|r| match &r.event {
            RTCEventLogEvent::CandidatePair {
                change: RTCEventLogPairChange::Selected,
                pair,
                ..
            } => Some(*pair),
            _ => None,
        })
        .expect("the selected pair is logged");
    for side in [selected.local, selected.remote] {
        assert_eq!(
            (side.typ, side.protocol, side.ipv6),
            (RTCIceCandidateType::Host, RTCIceProtocol::Udp, Some(false))
        );
    }
    assert!(log.windows(2).all(|w| w[0].at <= w[1].at), "in time order");
    let last = log.last().expect("records").at;
    assert!(last <= world.now.duration_since(world.start));
    let connected_at = log
        .iter()
        .find(|r| {
            r.event == RTCEventLogEvent::PeerConnectionState(RTCPeerConnectionState::Connected)
        })
        .expect("connected")
        .at;
    assert!(
        connected_at > Duration::ZERO,
        "virtual time passed before connecting"
    );

    let mut encoded = encode_event_log_header(Some(1));
    for record in log {
        record.encode(&mut encoded);
    }
    let decoded: Vec<RTCEventLogRecord> =
        RTCEventLogReader::new(&encoded)?.collect::<std::result::Result<_, _>>()?;
    assert_eq!(&decoded, log);

    // The sender has no log: it was never turned on.
    assert!(sending.log.is_empty());
    Ok(())
}
