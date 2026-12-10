//! Zero-SDP server-to-server link using `RTCPeerConnection::direct_api()` (0.8.0 DirectApi).
//!
//! Connects two `RTCPeerConnection` instances and exchanges both RTP media packets and
//! DataChannel messages **without creating, parsing, or exchanging a single line of SDP**.
//! Ideal for SFU-to-SFU cascading, media relay hops, and custom non-browser Rust peers.
//!
//! Run with:
//! ```sh
//! cargo run --example direct-cascade
//! ```
#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::BytesMut;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtci::peer_connection::direct::{DirectReceiveStream, DirectSendStream, RTCSctpCapabilities};
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::state::RTCPeerConnectionState;
use rtci::peer_connection::transport::{
    RTCDtlsParameters, RTCDtlsRole, RTCIceCandidateInit, RTCIceParameters, RTCIceRole,
};
use rtci::rtp;
use rtci::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind};
use rtci::sansio::Protocol;
use rtci::shared::{TransportContext, TransportMessage, TransportProtocol};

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
    let a_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53001);
    let b_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53002);

    let mut node_a = RTCPeerConnectionBuilder::new().build(now)?;
    let mut node_b = RTCPeerConnectionBuilder::new().build(now)?;

    // Out-of-band credential exchange (no SDP!).
    let (a_ufrag, a_pwd) = node_a.direct_api().local_ice_credentials()?;
    let (b_ufrag, b_pwd) = node_b.direct_api().local_ice_credentials()?;
    let a_fps = node_a.direct_api().local_dtls_fingerprints()?;
    let b_fps = node_b.direct_api().local_dtls_fingerprints()?;

    let opus = RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: 111,
    };

    // Declare matching send/receive RTP streams directly (SSRC 0xCA5C_0001).
    let ssrc = 0xCA5C_0001;
    let (_, sender_id) = node_a.direct_api().declare_send_stream(
        now,
        DirectSendStream {
            mid: Some("0".to_owned()),
            kind: RtpCodecKind::Audio,
            ssrc,
            rtx_ssrc: None,
            fec_ssrc: None,
            rid: None,
            codec: opus.clone(),
            rtx_payload_type: None,
            header_extensions: vec![],
            rtcp_reduced_size: true,
        },
    )?;
    let _ = node_b.direct_api().declare_receive_stream(
        now,
        DirectReceiveStream {
            mid: Some("0".to_owned()),
            kind: RtpCodecKind::Audio,
            ssrc,
            rtx_ssrc: None,
            rid: None,
            codec: opus,
            rtx_payload_type: None,
            header_extensions: vec![],
            track_id: None,
        },
    )?;

    // Enable SCTP DataChannel control plane directly (port 5000 <-> 5000).
    let dc_id = node_a.create_data_channel("cascade-ctrl", None)?.id();
    node_a
        .direct_api()
        .enable_sctp(now, RTCSctpCapabilities::default(), 5000, 5000)?;
    node_b
        .direct_api()
        .enable_sctp(now, RTCSctpCapabilities::default(), 5000, 5000)?;

    // Wire host candidates directly.
    let cand_a = RTCIceCandidateInit {
        candidate: format!(
            "candidate:1 1 udp 2130706431 127.0.0.1 {} typ host",
            a_addr.port()
        ),
        ..Default::default()
    };
    let cand_b = RTCIceCandidateInit {
        candidate: format!(
            "candidate:1 1 udp 2130706431 127.0.0.1 {} typ host",
            b_addr.port()
        ),
        ..Default::default()
    };
    node_a.direct_api().add_local_candidate(cand_a.clone())?;
    node_b.direct_api().add_local_candidate(cand_b.clone())?;
    node_a.direct_api().add_remote_candidate(cand_b)?;
    node_b.direct_api().add_remote_candidate(cand_a)?;

    // Start ICE + DTLS + SRTP directly.
    node_a.direct_api().start_transport(
        now,
        RTCIceRole::Controlling,
        RTCIceParameters {
            username_fragment: b_ufrag,
            password: b_pwd,
            ice_lite: false,
        },
        RTCDtlsParameters {
            role: RTCDtlsRole::Auto,
            fingerprints: b_fps,
        },
        true,
    )?;
    node_b.direct_api().start_transport(
        now,
        RTCIceRole::Controlled,
        RTCIceParameters {
            username_fragment: a_ufrag,
            password: a_pwd,
            ice_lite: false,
        },
        RTCDtlsParameters {
            role: RTCDtlsRole::Auto,
            fingerprints: a_fps,
        },
        true,
    )?;

    let mut connected = (false, false);
    let mut dc_open = false;
    let mut rtp_received = 0usize;
    let mut dc_received = false;

    for _ in 0..300 {
        pump(now, &mut node_a, &mut node_b, a_addr, b_addr);
        while let Some(ev) = node_a.poll_event() {
            match ev {
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                    RTCPeerConnectionState::Connected,
                ) => connected.0 = true,
                RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id))
                    if id == dc_id =>
                {
                    dc_open = true;
                    if let Some(mut dc) = node_a.data_channel(dc_id) {
                        dc.send_text(now, "cascade:ready")?;
                    }
                }
                _ => {}
            }
        }
        while let Some(ev) = node_b.poll_event() {
            if matches!(
                ev,
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(
                    RTCPeerConnectionState::Connected
                )
            ) {
                connected.1 = true;
            }
        }
        if connected == (true, true) && rtp_received < 5 {
            let pkt = rtp::Packet {
                header: rtp::header::Header {
                    version: 2,
                    payload_type: 111,
                    sequence_number: (rtp_received + 1) as u16,
                    timestamp: (rtp_received as u32) * 960,
                    ssrc,
                    ..Default::default()
                },
                payload: BytesMut::from(&b"opus-direct-payload"[..]).freeze(),
            };
            if let Some(mut sender) = node_a.rtp_sender(sender_id) {
                sender.write_rtp(now, pkt)?;
            }
        }
        while let Some(msg) = node_b.poll_read() {
            match msg.message {
                RTCMessage::RtpPacket(_, p) if p.header.ssrc == ssrc => rtp_received += 1,
                RTCMessage::DataChannelMessage(_, m) if m.data.as_ref() == b"cascade:ready" => {
                    dc_received = true;
                }
                _ => {}
            }
        }
        if dc_open && dc_received && rtp_received >= 5 {
            break;
        }
        now += Duration::from_millis(10);
        let _ = node_a.handle_timeout(now);
        let _ = node_b.handle_timeout(now);
    }

    assert!(dc_received && rtp_received >= 5);
    println!(
        "direct-cascade: exchanged {rtp_received} SRTP packets and DataChannel control message with ZERO SDP"
    );
    Ok(())
}
