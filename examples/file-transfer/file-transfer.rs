//! Chunked, back-pressured file transfer over a WebRTC SCTP DataChannel with SHA-256
//! integrity verification.
//!
//! Demonstrates:
//! - Opening a reliable, ordered SCTP DataChannel.
//! - Chunking a multi-megabyte payload into 16 KiB messages while honoring
//!   `buffered_amount` / `buffered_amount_low_threshold` back-pressure.
//! - Verifying end-to-end SHA-256 digest on the receiver using `rtci::crypto`.
//!
//! Run with:
//! ```sh
//! cargo run --example file-transfer
//! ```
#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::BytesMut;
use rtci::crypto::{HashAlgorithm, default_provider};
use rtci::data_channel::RTCDataChannelId;
use rtci::peer_connection::RTCPeerConnectionBuilder;
use rtci::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
use rtci::peer_connection::message::RTCMessage;
use rtci::peer_connection::transport::RTCIceCandidateInit;
use rtci::sansio::Protocol;
use rtci::shared::{TransportContext, TransportMessage, TransportProtocol};

const FILE_BYTES: usize = 512 * 1024; // 512 KiB deterministic payload
const CHUNK_SIZE: usize = 16 * 1024;
const HIGH_WATER_MARK: u64 = 128 * 1024;

fn pump(
    now: Instant,
    a: &mut rtci::peer_connection::RTCPeerConnection,
    b: &mut rtci::peer_connection::RTCPeerConnection,
    a_addr: SocketAddr,
    b_addr: SocketAddr,
) {
    for _ in 0..64 {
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
    let a_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 52001);
    let b_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 52002);

    let mut sender_pc = RTCPeerConnectionBuilder::new().build(now)?;
    let mut receiver_pc = RTCPeerConnectionBuilder::new().build(now)?;

    let dc_id: RTCDataChannelId = sender_pc.create_data_channel("file-transfer", None)?.id();

    sender_pc.add_local_candidate(RTCIceCandidateInit {
        candidate: format!(
            "candidate:1 1 udp 2130706431 127.0.0.1 {} typ host",
            a_addr.port()
        ),
        ..Default::default()
    })?;
    receiver_pc.add_local_candidate(RTCIceCandidateInit {
        candidate: format!(
            "candidate:1 1 udp 2130706431 127.0.0.1 {} typ host",
            b_addr.port()
        ),
        ..Default::default()
    })?;

    let offer = sender_pc.create_offer(None)?;
    sender_pc.set_local_description(now, offer.clone())?;
    receiver_pc.set_remote_description(now, offer)?;
    let answer = receiver_pc.create_answer(None)?;
    receiver_pc.set_local_description(now, answer.clone())?;
    sender_pc.set_remote_description(now, answer)?;

    // Deterministic synthetic file + expected SHA-256 digest.
    let payload: Vec<u8> = (0..FILE_BYTES)
        .map(|i| ((i * 31 + 7) & 0xFF) as u8)
        .collect();
    let provider = default_provider()?;
    let expected_sha = provider.crypto().hash(HashAlgorithm::Sha256, &payload)?;

    let mut open = false;
    let mut offset = 0usize;
    let mut received = Vec::with_capacity(FILE_BYTES);

    for _ in 0..2000 {
        pump(now, &mut sender_pc, &mut receiver_pc, a_addr, b_addr);

        while let Some(ev) = sender_pc.poll_event() {
            if matches!(
                ev,
                RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) if id == dc_id
            ) {
                open = true;
            }
        }
        while receiver_pc.poll_event().is_some() {}

        // Send chunks while under back-pressure high-water mark.
        if open && offset < payload.len() {
            while offset < payload.len() {
                let buffered = sender_pc
                    .data_channel(dc_id)
                    .map_or(0, |dc| dc.buffered_amount());
                if buffered >= HIGH_WATER_MARK {
                    break;
                }
                let end = (offset + CHUNK_SIZE).min(payload.len());
                if let Some(mut dc) = sender_pc.data_channel(dc_id) {
                    dc.send(now, BytesMut::from(&payload[offset..end]))?;
                }
                offset = end;
            }
        }

        while let Some(msg) = receiver_pc.poll_read() {
            if let RTCMessage::DataChannelMessage(_, dc_msg) = msg.message {
                received.extend_from_slice(&dc_msg.data);
            }
        }

        if received.len() >= FILE_BYTES {
            break;
        }
        now += Duration::from_millis(5);
        let _ = sender_pc.handle_timeout(now);
        let _ = receiver_pc.handle_timeout(now);
    }

    assert_eq!(received.len(), FILE_BYTES, "incomplete file transfer");
    let actual_sha = provider.crypto().hash(HashAlgorithm::Sha256, &received)?;
    assert_eq!(actual_sha, expected_sha, "SHA-256 mismatch");
    println!(
        "file-transfer: transferred {} KiB in {} KiB chunks; SHA-256 verified ({:02x}{:02x}{:02x}{:02x}...)",
        FILE_BYTES / 1024,
        CHUNK_SIZE / 1024,
        actual_sha[0],
        actual_sha[1],
        actual_sha[2],
        actual_sha[3],
    );
    Ok(())
}
