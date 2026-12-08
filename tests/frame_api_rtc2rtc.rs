//! The frame-level API (`rtci::frame`) between two `rtci` peer connections, in virtual time:
//! the sender writes encoded frames of three simulcast encodings (RFC 8853, one `FrameSender`
//! over the sender's `a=rid` encodings), the receiver gets the same frames back per stream
//! (`FrameReceiver`). A loss that is not repaired (no RTX here) is given up, the receiver asks
//! for a key frame with a PLI (RFC 4585 section 6.3.1), the sender's event names the layer
//! (RTCPeerConnectionEvent::OnKeyFrameRequest's rid), and the stream resumes from the key
//! frame the application then writes.

use anyhow::{Result, bail};
use bytes::Bytes;
use rtci::frame::{AssemblerConfig, EncodedFrame, FrameCodec, FrameReceiver, FrameSender};
use rtci::interceptor::Registry;
use rtci::media_stream::MediaStreamTrack;
use rtci::peer_connection::configuration::RTCConfigurationBuilder;
use rtci::peer_connection::configuration::interceptor_registry::{
    configure_simulcast_extension_headers, register_default_interceptors,
};
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtci::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
    RTCRtpEncodingParameters, RtpCodecKind,
};
use rtci::rtp_transceiver::{RTCRtpReceiverId, RTCRtpSenderId};
use rtci::sansio::Protocol;
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const CONNECT_WITHIN: Duration = Duration::from_secs(10);
const RIDS: [&str; 3] = ["q", "h", "f"];
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

struct Peer {
    pc: RTCPeerConnection,
    addr: SocketAddr,
    connected: bool,
    states: Vec<RTCPeerConnectionState>,
    receiver: Option<RTCRtpReceiverId>,
    frames: Option<FrameReceiver>,
    /// The sender's key-frame requests, as `FrameSender::key_frames_requested` reads them.
    events: Vec<RTCPeerConnectionEvent>,
}

impl Peer {
    /// VP8 with PLI (`nack pli`) and no RTX, the default interceptors and the simulcast header
    /// extensions.
    fn new(addr: &str) -> Result<Self> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: MIME_TYPE_VP8.to_owned(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: vec![RTCPFeedback {
                        typ: "nack".to_owned(),
                        parameter: "pli".to_owned(),
                    }],
                },
                payload_type: 96,
            },
            RtpCodecKind::Video,
        )?;
        configure_simulcast_extension_headers(&mut media_engine)?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
        let pc = RTCPeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build(Instant::now())?;
        Ok(Self {
            pc,
            addr: addr.parse()?,
            connected: false,
            states: Vec::new(),
            receiver: None,
            frames: None,
            events: Vec::new(),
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
}

/// The SSRC and sequence number of an SRTP packet on the wire, or `None` for anything else.
fn wire_rtp(datagram: &[u8]) -> Option<(u32, u16)> {
    if datagram.len() < 12 || datagram[0] >> 6 != 2 || (192..=223).contains(&datagram[1]) {
        return None;
    }
    let seq = u16::from_be_bytes([datagram[2], datagram[3]]);
    let ssrc = u32::from_be_bytes([datagram[8], datagram[9], datagram[10], datagram[11]]);
    Some((ssrc, seq))
}

struct World {
    peers: [Peer; 2],
    now: Instant,
    /// The sender's RTP packets (SSRC, sequence number) dropped on the way.
    drop: HashSet<(u32, u16)>,
    /// What the receiving application got, per SSRC: (RTP timestamp, key frame, bytes).
    received: BTreeMap<u32, Vec<(u32, bool, Bytes)>>,
}

impl World {
    fn pump(&mut self) -> Result<()> {
        loop {
            let mut in_flight = Vec::new();
            for (i, peer) in self.peers.iter_mut().enumerate() {
                while let Some(msg) = peer.pc.poll_write() {
                    in_flight.push((
                        i,
                        msg.transport.local_addr,
                        msg.transport.peer_addr,
                        msg.message,
                    ));
                }
            }
            if in_flight.is_empty() {
                break;
            }
            for (i, from, to, data) in in_flight {
                if i == 0 && wire_rtp(&data).is_some_and(|rtp| self.drop.contains(&rtp)) {
                    continue;
                }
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
            // The receiving application: frames in, key-frame requests out.
            let now = self.now;
            let peer = &mut self.peers[1];
            if let Some(frames) = peer.frames.as_mut() {
                frames.poll(&mut peer.pc, now)?;
            }
        }
        for peer in self.peers.iter_mut() {
            while let Some(event) = peer.pc.poll_event() {
                match &event {
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => {
                        if *state == RTCPeerConnectionState::Failed {
                            bail!("a peer's connection failed: {:?}", peer.states);
                        }
                        peer.connected = *state == RTCPeerConnectionState::Connected;
                        peer.states.push(*state);
                    }
                    RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                        peer.receiver.get_or_insert(init.receiver_id);
                    }
                    RTCPeerConnectionEvent::OnKeyFrameRequest { .. } => {
                        peer.events.push(event.clone());
                    }
                    _ => {}
                }
            }
            if peer.frames.is_none()
                && let Some(receiver) = peer.receiver
            {
                peer.frames = Some(FrameReceiver::new(
                    &mut peer.pc,
                    receiver,
                    AssemblerConfig::default(),
                )?);
            }
            while let Some(message) = peer.pc.poll_read() {
                if let RTCMessage::RtpPacket(_, packet) = message.message
                    && let Some(frames) = peer.frames.as_mut()
                {
                    frames.handle_rtp(self.now, &packet);
                }
            }
            if let Some(frames) = peer.frames.as_mut() {
                while let Some(frame) = frames.poll_frame() {
                    self.received.entry(frame.ssrc).or_default().push((
                        frame.rtp_timestamp,
                        frame.keyframe,
                        frame.data,
                    ));
                }
            }
        }
        Ok(())
    }

    /// Moves virtual time to `until`, firing every deadline on the way.
    fn run_until(&mut self, until: Instant) -> Result<()> {
        while self.now < until {
            let mut next = until;
            for peer in self.peers.iter_mut() {
                if let Some(deadline) = peer.pc.poll_timeout() {
                    next = next.min(deadline);
                }
                if let Some(deadline) = peer.frames.as_ref().and_then(FrameReceiver::poll_timeout) {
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

    /// The offerer sends three simulcast encodings; the answerer receives them.
    fn connected() -> Result<(Self, RTCRtpSenderId)> {
        let mut world = World {
            peers: [Peer::new("10.0.0.1:5000")?, Peer::new("10.0.0.2:5000")?],
            now: Instant::now(),
            drop: HashSet::new(),
            received: BTreeMap::new(),
        };
        let encodings = RIDS
            .iter()
            .enumerate()
            .map(|(i, rid)| RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    rid: (*rid).to_owned(),
                    ssrc: Some(0x0f00_0000 + i as u32),
                    ..Default::default()
                },
                active: true,
                ..Default::default()
            })
            .collect();
        let track = MediaStreamTrack::new(
            "frames".to_owned(),
            "frames".to_owned(),
            "frames".to_owned(),
            RtpCodecKind::Video,
            encodings,
        );
        let sender = world.peers[0].pc.add_track(track)?;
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
        let start = world.now;
        loop {
            world.pump()?;
            if world.peers.iter().all(|p| p.connected) {
                break;
            }
            if world.now.duration_since(start) >= CONNECT_WITHIN {
                bail!(
                    "not connected after {CONNECT_WITHIN:?}: {:?} / {:?}",
                    world.peers[0].states,
                    world.peers[1].states
                );
            }
            let next = world
                .peers
                .iter_mut()
                .filter_map(|p| p.pc.poll_timeout())
                .min()
                .unwrap_or(world.now);
            world.run_until(next.max(world.now + Duration::from_millis(1)))?;
        }
        Ok((world, sender))
    }

    /// Writes picture `n` to every encoding (a different size per layer), then lets one frame
    /// interval pass.
    fn send_picture(&mut self, video: &mut FrameSender, n: u32, key: &[usize]) -> Result<()> {
        let now = self.now;
        for encoding in 0..3 {
            let keyframe = key.contains(&encoding);
            let frame = EncodedFrame::new(
                frame_bytes(keyframe, 300 << encoding, n as u8 + encoding as u8),
                n * FrameCodec::Vp8.ticks(FRAME_INTERVAL),
            )
            .with_keyframe(keyframe);
            video.write_frame(&mut self.peers[0].pc, now, encoding, &frame)?;
        }
        self.pump()?;
        self.run_until(now + FRAME_INTERVAL)
    }
}

/// A VP8 frame: the frame tag's `P` bit is 0 on a key frame (RFC 6386 section 9.1).
fn frame_bytes(key: bool, len: usize, seed: u8) -> Bytes {
    let mut data: Vec<u8> = (0..len)
        .map(|i| ((i * 31 + seed as usize) % 255) as u8 + 1)
        .collect();
    data[0] = if key { 0x10 } else { 0x11 };
    Bytes::from(data)
}

#[test]
fn simulcast_frames_written_are_the_frames_received() -> Result<()> {
    let (mut world, sender) = World::connected()?;
    let mut video = FrameSender::new(&mut world.peers[0].pc, sender)?;
    assert_eq!(video.codec(), FrameCodec::Vp8);
    let encodings: Vec<(String, u32)> = video
        .encodings()
        .map(|(rid, ssrc)| (rid.to_owned(), ssrc))
        .collect();
    assert_eq!(
        encodings
            .iter()
            .map(|(r, _)| r.as_str())
            .collect::<Vec<_>>(),
        RIDS.to_vec()
    );
    assert_eq!(video.encoding_of("h"), Some(1));

    for n in 0..10 {
        let key: &[usize] = if n == 0 { &[0, 1, 2] } else { &[] };
        world.send_picture(&mut video, n, key)?;
    }
    world.run_until(world.now + Duration::from_millis(500))?;

    for (encoding, (rid, ssrc)) in encodings.iter().enumerate() {
        let got = world
            .received
            .get(ssrc)
            .unwrap_or_else(|| panic!("layer {rid} (ssrc {ssrc}) received"));
        assert_eq!(got.len(), 10, "layer {rid}: every frame, whole");
        assert!(got[0].1 && got[1..].iter().all(|f| !f.1));
        for (n, (_, _, data)) in got.iter().enumerate() {
            assert_eq!(
                data,
                &frame_bytes(n == 0, 300 << encoding, n as u8 + encoding as u8),
                "layer {rid}, frame {n}"
            );
        }
        // One frame interval on the 90 kHz clock between frames.
        assert!(got.windows(2).all(|w| w[1].0.wrapping_sub(w[0].0) == 2970));
    }
    assert_eq!(
        world.peers[1]
            .frames
            .as_ref()
            .map(FrameReceiver::key_frame_requests_sent),
        Some(0)
    );
    Ok(())
}

#[test]
fn a_loss_on_one_layer_brings_a_key_frame_request_for_that_layer() -> Result<()> {
    let (mut world, sender) = World::connected()?;
    let mut video = FrameSender::new(&mut world.peers[0].pc, sender)?;
    let ssrcs: Vec<u32> = video.encodings().map(|(_, ssrc)| ssrc).collect();
    for n in 0..3 {
        let key: &[usize] = if n == 0 { &[0, 1, 2] } else { &[] };
        world.send_picture(&mut video, n, key)?;
    }
    // The next packet of the highest layer ("f") is lost, and not repaired (no RTX).
    let next = video
        .packetizer(2)
        .map(|p| p.next_sequence_number())
        .expect("encoding 2");
    world.drop.insert((ssrcs[2], next));
    for n in 3..8 {
        world.send_picture(&mut video, n, &[])?;
    }
    world.run_until(world.now + Duration::from_millis(500))?;

    // The receiver gave the gap up and asked; the sender's event names layer "f" only.
    let requested: Vec<usize> = world.peers[0]
        .events
        .iter()
        .flat_map(|e| video.key_frames_requested(e))
        .collect();
    assert!(!requested.is_empty(), "a key-frame request arrived");
    assert!(requested.iter().all(|&e| e == 2), "{requested:?}");
    let before = world.received.get(&ssrcs[2]).map_or(0, Vec::len);
    assert_eq!(before, 3, "the frames after the loss are not decodable");
    assert_eq!(world.received.get(&ssrcs[0]).map(Vec::len), Some(8));

    // The application answers with a key frame on that layer: the stream resumes.
    world.peers[0].events.clear();
    for n in 8..11 {
        let key: &[usize] = if n == 8 { &[2] } else { &[] };
        world.send_picture(&mut video, n, key)?;
    }
    world.run_until(world.now + Duration::from_millis(200))?;
    let got = &world.received[&ssrcs[2]];
    assert_eq!(got.len(), 6);
    assert!(got[3].1, "the first frame after the loss is the key frame");
    Ok(())
}
