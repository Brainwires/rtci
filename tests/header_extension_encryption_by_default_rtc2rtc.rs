//! What two peer connections built with nothing but the defaults (the default codecs, the
//! default interceptors, no `rtpHeaderEncryptionPolicy` set) put on the wire, in virtual time:
//! the RTP header extensions travel encrypted (Cryptex, RFC 9335, offered and answered by
//! default as W3C webrtc-extensions 10.2 has it) and the RTCP SDES items do too (SRTCP).
//!
//! - AV1 RTP specification section 10: "Encryption of RTP Header Extensions such as the
//!   Dependency Descriptor is also RECOMMENDED, using techniques such as [RFC6904] or
//!   successor specifications."
//! - RFC 8852 section 5: "implementors are strongly encouraged to encrypt SDES items -- both
//!   in RTCP and RTP header extensions".

use anyhow::{Result, bail};
use bytes::Bytes;
use rtci::interceptor::Registry;
use rtci::media_stream::MediaStreamTrack;
use rtci::peer_connection::configuration::RTCConfigurationBuilder;
use rtci::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtci::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtci::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtci::rtp::codec::dependency_descriptor::{
    DEPENDENCY_DESCRIPTOR_URI, DecodeTargetIndication, DependencyDescriptorWriter,
    FrameDependencyStructure, FrameDependencyTemplate, RenderResolution,
};
use rtci::rtp::header::Header;
use rtci::rtp_transceiver::RTCRtpSenderId;
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtci::sansio::Protocol;
use rtci::shared::marshal::Unmarshal;
use rtci::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

const CONNECT_WITHIN: Duration = Duration::from_secs(10);
/// The two simulcast layers' RtpStreamIds: long enough that finding one in a datagram is no
/// accident of the ciphertext.
const RIDS: [&str; 2] = ["lowlayer7", "highlayer9"];
const FIRST_SSRC: u32 = 0x0c0d_e000;
const SDES_MID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
const SDES_RID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id";

struct Peer {
    pc: RTCPeerConnection,
    addr: SocketAddr,
    connected: bool,
    states: Vec<RTCPeerConnectionState>,
    /// The RTP packets `poll_read` yielded.
    read_rtp: Vec<rtci::rtp::Packet>,
    /// The SSRC and rid of every stream `OnTrack(OnOpen)` announced.
    opened: Vec<(u32, Option<String>)>,
}

impl Peer {
    /// A peer with the defaults only: the default codecs and interceptors (which register the
    /// MID, RtpStreamId and Dependency Descriptor header extensions for video), and the
    /// default header encryption policy.
    fn new(addr: &str) -> Result<Self> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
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
            read_rtp: Vec::new(),
            opened: Vec::new(),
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

/// Whether a datagram is an SRTCP packet (RFC 5761 section 4: packet types 192 to 223).
fn is_rtcp(datagram: &[u8]) -> bool {
    datagram.len() >= 8 && datagram[0] >> 6 == 2 && (192..=223).contains(&datagram[1])
}

/// Whether a datagram is an SRTP packet (RFC 7983: first byte 128 to 191, not RTCP).
fn is_rtp(datagram: &[u8]) -> bool {
    datagram.len() >= 12 && datagram[0] >> 6 == 2 && !is_rtcp(datagram)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

struct World {
    peers: [Peer; 2],
    now: Instant,
    /// Every datagram the first peer (the sender) put on the wire.
    wire: Vec<Vec<u8>>,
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
                if i == 0 {
                    self.wire.push(data.to_vec());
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
                    RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                        peer.opened.push((init.ssrc, init.rid));
                    }
                    _ => {}
                }
            }
            while let Some(message) = peer.pc.poll_read() {
                if let RTCMessage::RtpPacket(_, packet) = message.message {
                    peer.read_rtp.push(packet);
                }
            }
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

    /// The first peer sends a VP8 track in two simulcast layers (`RIDS`); the second
    /// answers. Neither sets anything but the track. Connected over host candidates.
    fn connected() -> Result<(Self, RTCRtpSenderId)> {
        let mut world = World {
            peers: [Peer::new("10.0.0.1:5000")?, Peer::new("10.0.0.2:5000")?],
            now: Instant::now(),
            wire: Vec::new(),
        };
        let encodings = RIDS
            .iter()
            .enumerate()
            .map(|(i, rid)| RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    rid: (*rid).to_owned(),
                    ssrc: Some(FIRST_SSRC + i as u32),
                    ..Default::default()
                },
                active: true,
                ..Default::default()
            })
            .collect();
        let track = MediaStreamTrack::new(
            "defaults-stream".to_owned(),
            "defaults".to_owned(),
            "defaults".to_owned(),
            RtpCodecKind::Video,
            encodings,
        );
        let sender = world.peers[0].pc.add_track(track)?;

        let now = world.now;
        let offer = world.peers[0].pc.create_offer(None)?;
        assert!(offer.sdp.contains("a=cryptex"), "{}", offer.sdp);
        world.peers[0]
            .pc
            .set_local_description(now, offer.clone())?;
        world.peers[1].pc.set_remote_description(now, offer)?;
        let answer = world.peers[1].pc.create_answer(None)?;
        assert!(answer.sdp.contains("a=cryptex"), "{}", answer.sdp);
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
        while !world.peers.iter().all(|p| p.connected) {
            if world.now.duration_since(start) >= CONNECT_WITHIN {
                bail!(
                    "not connected: {:?} / {:?}",
                    world.peers[0].states,
                    world.peers[1].states
                );
            }
            let next = world.now + Duration::from_millis(10);
            world.run_until(next)?;
        }
        // The precondition of every test here: the defaults negotiated Cryptex both ways.
        assert!(world.peers[0].pc.cryptex_negotiated());
        assert!(world.peers[1].pc.cryptex_negotiated());
        Ok((world, sender))
    }

    /// Each layer's (rid, SSRC), the VP8 payload type, and the id the sender negotiated
    /// `uri` under, if it did.
    fn sending(
        &mut self,
        sender: RTCRtpSenderId,
        uri: &str,
    ) -> (Vec<(String, u32)>, u8, Option<u8>) {
        let mut sender = self.peers[0].pc.rtp_sender(sender).expect("sender");
        let parameters = sender.get_parameters();
        let pt = parameters
            .rtp_parameters
            .codecs
            .iter()
            .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_VP8))
            .expect("VP8 is negotiated")
            .payload_type;
        let id = parameters
            .rtp_parameters
            .header_extensions
            .iter()
            .find(|e| e.uri == uri)
            .and_then(|e| u8::try_from(e.id).ok());
        let layers = parameters
            .encodings
            .iter()
            .map(|e| {
                (
                    e.rtp_coding_parameters.rid.clone(),
                    e.rtp_coding_parameters.ssrc.expect("an SSRC"),
                )
            })
            .collect();
        (layers, pt, id)
    }

    /// Writes `packets` packets on every layer, 20 ms apart, the first from `first`.
    fn send_media(&mut self, sender: RTCRtpSenderId, first: u16, packets: u16) -> Result<()> {
        let (layers, pt, _) = self.sending(sender, SDES_MID_URI);
        for n in 0..packets {
            let now = self.now;
            let sequence_number = first.wrapping_add(n);
            for (_, ssrc) in &layers {
                self.peers[0]
                    .pc
                    .rtp_sender(sender)
                    .expect("sender")
                    .write_rtp(
                        now,
                        rtci::rtp::Packet {
                            header: Header {
                                version: 2,
                                payload_type: pt,
                                sequence_number,
                                timestamp: u32::from(sequence_number) * 3000,
                                ssrc: *ssrc,
                                marker: true,
                                ..Default::default()
                            },
                            payload: Bytes::from(vec![0x10u8; 200]),
                        },
                    )?;
            }
            self.pump()?;
            self.run_until(now + Duration::from_millis(20))?;
        }
        Ok(())
    }
}

/// The header of an SRTP datagram (SRTP leaves the header and the extension block's
/// profile and length in the clear, RFC 3711 section 3.1, RFC 9335 section 5.1).
fn header_of(datagram: &[u8]) -> Option<Header> {
    is_rtp(datagram)
        .then(|| Header::unmarshal(&mut &datagram[..]).ok())
        .flatten()
}

/// Whether a header's extension block is protected with Cryptex: its profile is 0xC0DE
/// (one-byte elements) or 0xC2DE (two-byte elements), RFC 9335 section 5.1.
fn is_cryptex(header: &Header) -> bool {
    header.extension && matches!(header.extension_profile, 0xC0DE | 0xC2DE)
}

fn l1t1() -> FrameDependencyStructure {
    FrameDependencyStructure {
        template_id_offset: 0,
        num_decode_targets: 1,
        num_chains: 1,
        decode_target_protected_by: vec![0],
        resolutions: vec![RenderResolution {
            width: 640,
            height: 360,
        }],
        templates: vec![
            FrameDependencyTemplate {
                spatial_id: 0,
                temporal_id: 0,
                dtis: DecodeTargetIndication::from_symbols("S").expect("indications"),
                fdiffs: vec![],
                chain_fdiffs: vec![0],
            },
            FrameDependencyTemplate {
                spatial_id: 0,
                temporal_id: 0,
                dtis: DecodeTargetIndication::from_symbols("S").expect("indications"),
                fdiffs: vec![1],
                chain_fdiffs: vec![1],
            },
        ],
    }
}

/// AV1 RTP specification section 10: "Encryption of RTP Header Extensions such as the
/// Dependency Descriptor is also RECOMMENDED, using techniques such as [RFC6904] or successor
/// specifications." Between two default peers the Dependency Descriptor is negotiated (the
/// default header extensions) and Cryptex (RFC 9335, a successor of RFC 6904) is too: a
/// packet written with a Dependency Descriptor element leaves with the Cryptex profile and
/// without the element's bytes anywhere in the datagram, and the receiver reads the element
/// as it was written.
#[test]
fn two_default_peers_send_the_dependency_descriptor_encrypted() -> Result<()> {
    let (mut world, sender) = World::connected()?;
    let (layers, pt, dd_id) = world.sending(sender, DEPENDENCY_DESCRIPTOR_URI);
    let dd_id = dd_id.expect("the Dependency Descriptor is negotiated by default");
    let ssrc = layers[0].1;

    let structure = l1t1();
    let mut writer = DependencyDescriptorWriter::new(structure.clone(), 77)?;
    let key = writer.next_frame(&structure.templates[0], true)?;
    let dd = key.packet(true, true)?;
    assert!(dd.len() >= 8, "a descriptor with its structure: {dd:?}");

    let mut header = Header {
        version: 2,
        payload_type: pt,
        sequence_number: 500,
        timestamp: 90_000,
        ssrc,
        marker: true,
        ..Default::default()
    };
    header.set_extension_upgrading(dd_id, dd.clone())?;
    let now = world.now;
    let before = world.wire.len();
    world.peers[0]
        .pc
        .rtp_sender(sender)
        .expect("sender")
        .write_rtp(
            now,
            rtci::rtp::Packet {
                header,
                payload: Bytes::from(vec![0x10u8; 100]),
            },
        )?;
    world.pump()?;
    world.run_until(now + Duration::from_millis(50))?;

    let on_wire: Vec<&Vec<u8>> = world.wire[before..]
        .iter()
        .filter(|d| header_of(d).is_some_and(|h| h.ssrc == ssrc && h.sequence_number == 500))
        .collect();
    assert_eq!(on_wire.len(), 1, "the packet left once");
    let wire_header = header_of(on_wire[0]).expect("an RTP header");
    assert!(
        is_cryptex(&wire_header),
        "the extension block is protected with Cryptex: profile {:#x}",
        wire_header.extension_profile
    );
    assert!(
        !contains(on_wire[0], &dd),
        "the Dependency Descriptor is not in the clear on the wire"
    );

    let read = world.peers[1]
        .read_rtp
        .iter()
        .find(|p| p.header.ssrc == ssrc && p.header.sequence_number == 500)
        .expect("the receiver read the packet");
    assert_eq!(
        read.header.get_extension(dd_id),
        Some(dd),
        "the receiver reads the descriptor as it was written"
    );
    Ok(())
}

/// RFC 8852 section 5: "implementors are strongly encouraged to encrypt SDES items -- both in
/// RTCP and RTP header extensions". The header extension half, between two default peers: the
/// sender stamps the MID and each layer's RtpStreamId (RFC 8852 section 3.1) on its packets,
/// and every one of its RTP packets that carries a header extension block leaves with the
/// Cryptex profile, no RtpStreamId in the clear in any of them, while the receiver binds each
/// layer by the RtpStreamId it decrypted.
#[test]
fn two_default_peers_send_mid_and_rid_header_extensions_encrypted() -> Result<()> {
    let (mut world, sender) = World::connected()?;
    let (layers, _, mid_id) = world.sending(sender, SDES_MID_URI);
    let (_, _, rid_id) = world.sending(sender, SDES_RID_URI);
    assert!(
        mid_id.is_some(),
        "the MID extension is negotiated by default"
    );
    assert!(
        rid_id.is_some(),
        "the RtpStreamId extension is negotiated by default"
    );
    assert_eq!(
        layers
            .iter()
            .map(|(rid, _)| rid.as_str())
            .collect::<Vec<_>>(),
        RIDS.to_vec()
    );
    let before = world.wire.len();
    world.send_media(sender, 1000, 25)?;

    let rtp: Vec<(&Vec<u8>, Header)> = world.wire[before..]
        .iter()
        .filter_map(|d| header_of(d).map(|h| (d, h)))
        .collect();
    for (_, ssrc) in &layers {
        let of_layer: Vec<&Header> = rtp
            .iter()
            .filter(|(_, h)| h.ssrc == *ssrc)
            .map(|(_, h)| h)
            .collect();
        assert!(
            of_layer.len() >= 25,
            "layer {ssrc:#x} sent: {}",
            of_layer.len()
        );
        assert!(
            of_layer.iter().all(|h| h.extension),
            "every packet of layer {ssrc:#x} carries its MID and RtpStreamId"
        );
    }
    let with_extensions: Vec<&(&Vec<u8>, Header)> =
        rtp.iter().filter(|(_, h)| h.extension).collect();
    assert!(
        with_extensions.iter().all(|(_, h)| is_cryptex(h)),
        "every extension block on the wire is protected with Cryptex: {:?}",
        with_extensions
            .iter()
            .map(|(_, h)| (h.ssrc, h.extension_profile))
            .filter(|(_, profile)| !matches!(profile, 0xC0DE | 0xC2DE))
            .collect::<Vec<_>>()
    );
    for rid in RIDS {
        assert!(
            !rtp.iter().any(|(d, _)| contains(d, rid.as_bytes())),
            "the RtpStreamId {rid} is not in the clear in any RTP packet"
        );
    }
    for (rid, ssrc) in &layers {
        assert!(
            world.peers[1].opened.contains(&(*ssrc, Some(rid.clone()))),
            "the receiver bound layer {rid} (ssrc {ssrc:#x}) by its RtpStreamId: {:?}",
            world.peers[1].opened
        );
    }
    Ok(())
}

/// RFC 8852 section 5, the RTCP half: the SDES items of the sender's RTCP packets (the CNAME
/// of RFC 3550 section 6.5.1, and the MID / RtpStreamId items RFC 9143 section 15.1 and RFC
/// 8852 section 3.1 define) are sent in SRTCP with encryption on (RFC 3711 section 3.4): over
/// three seconds of media the receiver learns the sender's CNAME from them, and no RTCP
/// datagram on the wire has the CNAME or an RtpStreamId in the clear.
#[test]
fn two_default_peers_send_rtcp_sdes_items_encrypted() -> Result<()> {
    let (mut world, sender) = World::connected()?;
    let (layers, _, _) = world.sending(sender, SDES_MID_URI);
    world.send_media(sender, 2000, 150)?;

    let cname = world.peers[0].pc.rtcp_cname().to_owned();
    assert!(cname.len() >= 8, "a CNAME to look for: {cname:?}");
    assert_eq!(
        world.peers[1].pc.remote_rtcp_cname(layers[0].1),
        Some(cname.as_str()),
        "the receiver read the sender's SDES"
    );
    let rtcp: Vec<&Vec<u8>> = world.wire.iter().filter(|d| is_rtcp(d)).collect();
    assert!(rtcp.len() >= 2, "the sender sent RTCP: {}", rtcp.len());
    assert!(
        !rtcp.iter().any(|d| contains(d, cname.as_bytes())),
        "the CNAME is not in the clear in any RTCP packet"
    );
    for rid in RIDS {
        assert!(
            !rtcp.iter().any(|d| contains(d, rid.as_bytes())),
            "the RtpStreamId {rid} is not in the clear in any RTCP packet"
        );
    }
    Ok(())
}
