//! End-to-end encrypted (E2EE) WebRTC media using RFC 9605 SFrame (`rtci::sframe`).
//!
//! Unlike the legacy `insertable-streams` demo (which XORs bytes with `0xAA`), this example
//! uses real authenticated RFC 9605 SFrame encryption (`AES-128-CTR-HMAC-SHA256-80`) with
//! key ratcheting (`SenderKeyRatchet` / `SenderKeyReceiver`) over a live in-memory WebRTC
//! `RTCPeerConnection` link — demonstrating that an SFU / middlebox sees only authenticated
//! SFrame ciphertext while Alice and Bob encrypt, decrypt, rotate keys, and reject tampered
//! frames.
//!
//! Run with:
//! ```sh
//! cargo run --example sframe-e2ee
//! ```
#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::BytesMut;
use rtci::media_stream::MediaStreamTrack;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::media_engine::{MIME_TYPE_VP8, MediaEngine};
use rtci::peer_connection::event::RTCPeerConnectionEvent;
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::RTCIceCandidateInit;
use rtci::rtp;
use rtci::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtci::sansio::Protocol;
use rtci::sframe::{CipherSuite, SFrameContext, ratchet_base_key};
use rtci::shared::{TransportContext, TransportMessage, TransportProtocol};

fn add_loopback_host(pc: &mut rtci::peer_connection::RTCPeerConnection, port: u16) -> Result<()> {
    pc.add_local_candidate(RTCIceCandidateInit {
        candidate: format!("candidate:1 1 udp 2130706431 127.0.0.1 {port} typ host"),
        ..Default::default()
    })?;
    Ok(())
}

fn pump(
    now: Instant,
    a: &mut rtci::peer_connection::RTCPeerConnection,
    b: &mut rtci::peer_connection::RTCPeerConnection,
    a_addr: SocketAddr,
    b_addr: SocketAddr,
) {
    for _ in 0..32 {
        let mut moved = false;
        while let Some(tx) = a.poll_write() {
            moved = true;
            let _ = b.handle_read(TransportMessage {
                now,
                transport: TransportContext {
                    local_addr: b_addr,
                    peer_addr: a_addr,
                    transport_protocol: TransportProtocol::UDP,
                    ecn: tx.transport.ecn,
                },
                message: tx.message,
            });
        }
        while let Some(tx) = b.poll_write() {
            moved = true;
            let _ = a.handle_read(TransportMessage {
                now,
                transport: TransportContext {
                    local_addr: a_addr,
                    peer_addr: b_addr,
                    transport_protocol: TransportProtocol::UDP,
                    ecn: tx.transport.ecn,
                },
                message: tx.message,
            });
        }
        if !moved {
            break;
        }
    }
}

fn main() -> Result<()> {
    let mut now = Instant::now();
    let a_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51001);
    let b_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51002);

    let mut me_a = MediaEngine::default();
    me_a.register_default_codecs()?;
    let mut me_b = MediaEngine::default();
    me_b.register_default_codecs()?;

    let mut alice = RTCPeerConnectionBuilder::new()
        .with_media_engine(me_a)
        .build(now)?;
    let mut bob = RTCPeerConnectionBuilder::new()
        .with_media_engine(me_b)
        .build(now)?;

    let ssrc = 0x5F8A_0001;
    let vp8_codec = RTCRtpCodec {
        mime_type: MIME_TYPE_VP8.to_owned(),
        clock_rate: 90_000,
        channels: 0,
        sdp_fmtp_line: String::new(),
        rtcp_feedback: vec![],
    };
    let track = MediaStreamTrack::new(
        "sframe-stream".to_owned(),
        "video-0".to_owned(),
        "video-0".to_owned(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: vp8_codec.clone(),
            ..Default::default()
        }],
    );
    let sender_id = alice.add_track(track)?;

    add_loopback_host(&mut alice, a_addr.port())?;
    add_loopback_host(&mut bob, b_addr.port())?;

    let offer = alice.create_offer(None)?;
    alice.set_local_description(now, offer.clone())?;
    bob.set_remote_description(now, offer)?;
    let answer = bob.create_answer(None)?;
    bob.set_local_description(now, answer.clone())?;
    alice.set_remote_description(now, answer)?;

    // Drive ICE + DTLS + SRTP to Connected.
    let mut a_connected = false;
    let mut b_connected = false;
    for _ in 0..200 {
        pump(now, &mut alice, &mut bob, a_addr, b_addr);
        while let Some(ev) = alice.poll_event() {
            if matches!(
                ev,
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                    RTCPeerConnectionState::Connected
                )
            ) {
                a_connected = true;
            }
        }
        while let Some(ev) = bob.poll_event() {
            if matches!(
                ev,
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                    RTCPeerConnectionState::Connected
                )
            ) {
                b_connected = true;
            }
        }
        if a_connected && b_connected {
            break;
        }
        now += Duration::from_millis(10);
        let _ = alice.handle_timeout(now);
        let _ = bob.handle_timeout(now);
    }
    assert!(a_connected && b_connected, "DTLS/SRTP failed to connect");

    // Set up RFC 9605 SFrame contexts (AES-128-CTR-HMAC-SHA256-80) with epoch 0 and ratcheted epoch 1.
    let suite = CipherSuite::Aes128CtrHmacSha256_80;
    let key_epoch_0 = b"rtci-sframe-demo-key-epoch-00001";
    let key_epoch_1 = ratchet_base_key(
        rtci::crypto::default_provider()?.crypto(),
        suite,
        key_epoch_0,
    )?;

    let mut sender_sf = SFrameContext::with_default_provider(suite)?;
    sender_sf.add_send_key(1, key_epoch_0)?;
    sender_sf.add_send_key(2, key_epoch_1.as_ref())?;

    let mut receiver_sf = SFrameContext::with_default_provider(suite)?;
    receiver_sf.add_recv_key(1, key_epoch_0)?;
    receiver_sf.add_recv_key(2, key_epoch_1.as_ref())?;

    let pt = alice
        .rtp_sender(sender_id)
        .and_then(|mut s| {
            s.get_parameters()
                .rtp_parameters
                .codecs
                .first()
                .map(|c| c.payload_type)
        })
        .unwrap_or(96);
    let _ = RTCRtpCodecParameters {
        rtp_codec: vp8_codec,
        payload_type: pt,
    };

    // Send 10 E2EE video frames, rotating KID 1 -> KID 2 halfway through.
    let mut decrypted_frames = 0usize;
    for seq in 0u16..10 {
        let kid = if seq < 5 { 1 } else { 2 };
        let plaintext = format!("encoded-vp8-frame-{seq:02}-kid-{kid}").into_bytes();
        let aad = ssrc.to_be_bytes();
        let ciphertext = sender_sf.encrypt(kid, &aad, &plaintext)?;

        let pkt = rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                payload_type: pt,
                sequence_number: seq + 1,
                timestamp: u32::from(seq) * 3000,
                ssrc,
                marker: true,
                ..Default::default()
            },
            payload: BytesMut::from(&ciphertext[..]).freeze(),
        };
        if let Some(mut sender) = alice.rtp_sender(sender_id) {
            sender.write_rtp(now, pkt)?;
        }
        pump(now, &mut alice, &mut bob, a_addr, b_addr);

        while let Some(msg) = bob.poll_read() {
            if let RTCMessage::RtpPacket(_, rtp_pkt) = msg.message {
                let clear = receiver_sf.decrypt(&aad, &rtp_pkt.payload)?;
                assert_eq!(clear, plaintext);
                decrypted_frames += 1;
            }
        }
        now += Duration::from_millis(33);
    }

    // Verify tamper detection: flipping 1 bit of ciphertext must fail authentication.
    let mut tampered = sender_sf.encrypt(2, &ssrc.to_be_bytes(), b"sensitive-keyframe")?;
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert!(receiver_sf.decrypt(&ssrc.to_be_bytes(), &tampered).is_err());

    println!(
        "sframe-e2ee: verified {decrypted_frames}/10 RFC 9605 SFrame frames across key rotation (KID 1 -> 2) and tamper rejection"
    );
    Ok(())
}
