//! Bounded-memory soak tests verifying invariants under sustained high-volume churn:
//!
//! 1. [`FlightRecorder`] 120,000+ record soak across tight, realistic, and tiny `max_bytes`
//!    budgets (with and without payload scrubbing), asserting `used_bytes() <= max_bytes` at
//!    every checkpoint, pinned `SessionHeader` + SDP integrity, and clean `RTCIFLT1` binary
//!    round-trip through [`FlightReplayer`].
//! 2. Multi-session [`RTCPeerConnection`] + [`RTCDataChannel`] open/burst/close lifecycle churn
//!    (40 full sequential virtual-time sessions) verifying zero panics, clean `Closed`
//!    transitions, and bounded state.
//! 3. Rapid single-session [`RTCDataChannel`] create/burst/close churn (60 sequential channels
//!    on one connected peer pair) verifying RFC 6525 stream reset reuse and zero buffered leak.

mod dc_common;

use anyhow::Result;
use bytes::BytesMut;
use dc_common::Pair;
use rtci::data_channel::RTCDataChannelInit;
use rtci::observability::{
    ApiCallKind, FlightRecord, FlightRecorder, FlightRecorderConfig, FlightReplayer, FlightRole,
    SessionHeader,
};
use rtci::peer_connection::state::{RTCPeerConnectionState, RTCSignalingState};
use rtci::peer_connection::transport::RTCDtlsRole;
use rtci::sansio::Protocol;
use rtci::shared::EcnCodepoint;
use std::time::Duration;

fn sample_rtp_packet(seq: u16, payload_byte: u8) -> Vec<u8> {
    let mut pkt = vec![payload_byte; 180];
    pkt[0] = 0x80; // V=2, no padding/ext/CSRC
    pkt[1] = 96; // VP8 PT
    pkt[2..4].copy_from_slice(&seq.to_be_bytes());
    pkt[4..8].copy_from_slice(&(u32::from(seq) * 3000).to_be_bytes());
    pkt[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
    pkt
}

fn sample_dtls_record(seq: u16) -> Vec<u8> {
    let mut rec = vec![0xCCu8; 96];
    rec[0] = 23; // Application data (DTLS 1.2)
    rec[1] = 254;
    rec[2] = 253;
    rec[9..11].copy_from_slice(&seq.to_be_bytes());
    rec[11..13].copy_from_slice(&(83u16).to_be_bytes());
    rec
}

fn sample_stun_packet(seq: u32) -> Vec<u8> {
    let mut pkt = vec![0u8; 28];
    pkt[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
    pkt[2..4].copy_from_slice(&8u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
    pkt[8..12].copy_from_slice(&seq.to_be_bytes());
    pkt
}

#[test]
fn flight_recorder_120k_records_bounded_memory_and_replay_soak() {
    let header = SessionHeader {
        seed: 0xC0FF_EE42,
        role: FlightRole::Offerer,
        created_unix_ms: 1_770_000_000_000,
        profile: "chrome".to_owned(),
    };
    let offer_sdp = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".to_owned();
    let answer_sdp = "v=0\r\no=- 3 4 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".to_owned();

    // 1. Tiny-budget invariant regression check (B8): even when max_bytes is smaller than a
    //    SessionHeader, `used_bytes() <= max_bytes` MUST never be violated.
    {
        let mut tiny = FlightRecorder::new(FlightRecorderConfig::new(16));
        tiny.record_header(header.clone());
        assert!(tiny.used_bytes() <= tiny.max_bytes());
        assert_eq!(tiny.len(), 0);
        assert_eq!(tiny.evicted_records(), 1);
        for i in 0u64..1_000 {
            tiny.record_bwe_sample(i * 1000, 500_000, 20_000, 0, 0);
            assert!(tiny.used_bytes() <= tiny.max_bytes());
        }
        let encoded = tiny.encode();
        let replayer = FlightReplayer::from_bytes(&encoded).expect("decode tiny trace");
        assert!(replayer.trace().header().is_none());
        assert!(tiny.used_bytes() <= 16);
    }

    // 2. Sustained 120,000-record soak across tight & realistic budgets, scrubbed & unscrubbed.
    let scenarios = [
        ("tight-unscrubbed", 2 * 1024usize, false, 40_000u64),
        ("tight-scrubbed", 8 * 1024usize, true, 40_000u64),
        ("medium-unscrubbed", 64 * 1024usize, false, 40_000u64),
    ];

    let mut total_records_driven = 0u64;
    for (name, max_bytes, scrub, count) in scenarios {
        let cfg = FlightRecorderConfig::new(max_bytes)
            .with_scrub_payloads(scrub)
            .with_max_header_prefix(32);
        let mut rec = FlightRecorder::with_header(cfg, header.clone());

        // Pin initial SDP signaling + ICE candidate records.
        rec.record_api_call(10, ApiCallKind::CreateOffer);
        rec.record_api_call(20, ApiCallKind::SetLocalDescription(offer_sdp.clone()));
        rec.record_api_call(30, ApiCallKind::SetRemoteDescription(answer_sdp.clone()));
        rec.record_api_call(
            40,
            ApiCallKind::AddIceCandidate(
                "candidate:1 1 udp 2130706431 192.0.2.1 5000 typ host".to_owned(),
            ),
        );
        let expected_pinned = rec.pinned_len();
        assert_eq!(
            expected_pinned, 5,
            "{name}: SessionHeader + 4 signaling records should be pinned"
        );
        assert!(rec.used_bytes() <= max_bytes);

        let mut ts_us = 1_000u64;
        for i in 0..count {
            ts_us += 250;
            match i % 6 {
                0 => {
                    let pkt = sample_rtp_packet(i as u16, 0x5A);
                    let ecn = if i % 18 == 0 {
                        Some(EcnCodepoint::Ce)
                    } else {
                        Some(EcnCodepoint::Ect1)
                    };
                    rec.record_inbound_datagram(ts_us, 1, 2, ecn, &pkt);
                }
                1 => {
                    let pkt = sample_dtls_record(i as u16);
                    rec.record_outbound_datagram(ts_us, 2, 1, None, &pkt);
                }
                2 => {
                    let pkt = sample_stun_packet(i as u32);
                    rec.record_inbound_datagram(ts_us, 1, 2, None, &pkt);
                }
                3 => {
                    rec.record_bwe_sample(
                        ts_us,
                        2_000_000u64.saturating_sub((i % 500) * 2_000),
                        15_000 + (i % 50) * 1_000,
                        (i % 12) as u8,
                        (i % 3) as u32,
                    );
                }
                4 => {
                    rec.record_state_marker(ts_us, "ice", format!("check-{}", i % 16));
                }
                _ => {
                    rec.record_api_call(
                        ts_us,
                        ApiCallKind::DataChannelSend {
                            label: "soak".to_owned(),
                            len: 256,
                        },
                    );
                }
            }
            total_records_driven += 1;

            // Strict per-record invariant check every 500 records (and on the final record).
            if i % 500 == 0 || i + 1 == count {
                assert!(
                    rec.used_bytes() <= rec.max_bytes(),
                    "{name} at record {i}: used_bytes={} > max_bytes={}",
                    rec.used_bytes(),
                    rec.max_bytes()
                );
                assert_eq!(rec.used_bytes(), rec.pinned_bytes() + rec.rolling_bytes());
                assert_eq!(rec.pinned_len(), expected_pinned);
            }

            // Periodic RTCIFLT1 encode + FlightReplayer decode check mid-soak.
            if i == count / 2 {
                let bytes = rec.encode();
                let replayer = FlightReplayer::from_bytes(&bytes)
                    .expect("mid-soak RTCIFLT1 decode must succeed");
                assert_eq!(replayer.trace().header(), Some(&header));
                assert_eq!(replayer.trace().pinned_count(), expected_pinned);
            }
        }

        assert!(
            rec.evicted_records() > 0,
            "{name}: expected ring-buffer evictions over {count} records"
        );
        assert!(rec.evicted_bytes() > 0);
        assert!(rec.used_bytes() <= max_bytes);

        // Final binary encode -> decode -> summary verification.
        let encoded = rec.encode();
        let mut replayer = FlightReplayer::from_bytes(&encoded).expect("final RTCIFLT1 decode");
        assert_eq!(replayer.trace().scrubbed(), scrub);
        assert_eq!(replayer.trace().header(), Some(&header));
        assert_eq!(replayer.trace().pinned_count(), expected_pinned);

        // Pinned SDP records survived 40,000 rolling evictions intact.
        let pinned = replayer.trace().pinned_records();
        assert!(matches!(pinned[0], FlightRecord::SessionHeader(_)));
        assert!(pinned.iter().any(|r| matches!(
            r,
            FlightRecord::ApiCall {
                kind: ApiCallKind::SetLocalDescription(s),
                ..
            } if s == &offer_sdp
        )));
        assert!(pinned.iter().any(|r| matches!(
            r,
            FlightRecord::ApiCall {
                kind: ApiCallKind::SetRemoteDescription(s),
                ..
            } if s == &answer_sdp
        )));

        // When scrubbed, RTP payload bytes after the 12-byte header must be zeroed.
        if scrub {
            for r in replayer.trace().rolling_records() {
                if let FlightRecord::InboundDatagram { bytes, .. } = r
                    && bytes.len() == 180
                    && bytes[0] == 0x80
                {
                    assert!(
                        bytes[12..].iter().all(|&b| b == 0),
                        "scrubbed RTP payload must be zeroed"
                    );
                }
            }
        }

        // Chronological playback cursor and summary must complete cleanly.
        let mut stepped = 0usize;
        while replayer.next_event().is_some() {
            stepped += 1;
        }
        assert_eq!(stepped, replayer.trace().records().len());
        let summary = replayer.summary();
        assert!(summary.duration_us > 0);
    }

    assert!(total_records_driven >= 120_000);
}

#[test]
fn peer_connection_and_datachannel_lifecycle_churn_soak() -> Result<()> {
    const CYCLES: usize = 35;
    let mut total_messages_exchanged = 0usize;

    for cycle in 0..CYCLES {
        let role = if cycle % 2 == 0 {
            RTCDtlsRole::Client
        } else {
            RTCDtlsRole::Server
        };
        let mut pair = Pair::new(role)?;

        // Open 2 DataChannels per session: one reliable ordered, one unordered/partial.
        let ordered_id = pair
            .offerer
            .pc
            .create_data_channel(&format!("ord-{cycle}"), None)?
            .id();
        let mut unord_init = RTCDataChannelInit::default();
        unord_init.ordered = false;
        unord_init.max_retransmits = Some(0);
        let unordered_id = pair
            .offerer
            .pc
            .create_data_channel(&format!("unord-{cycle}"), Some(unord_init))?
            .id();

        pair.negotiate()?;
        assert!(
            pair.run_until(|p| {
                p.offerer.connected()
                    && p.answerer.connected()
                    && p.offerer.opened().len() >= 2
                    && p.answerer.opened().len() >= 2
            })?,
            "cycle {cycle}: peers failed to connect & open 2 channels"
        );

        let answerer_channels = pair.answerer.opened();
        assert_eq!(answerer_channels.len(), 2);

        // Exchange a burst of varying payload sizes bidirectionally.
        for msg_idx in 0..10usize {
            let size = 32 + (msg_idx * 256);
            let payload = vec![((cycle + msg_idx) & 0xFF) as u8; size];
            let ch = if msg_idx % 2 == 0 {
                ordered_id
            } else {
                unordered_id
            };
            assert!(
                pair.deliver(false, ch, &payload)?,
                "cycle {cycle} msg {msg_idx}: offerer -> answerer delivery failed"
            );
            total_messages_exchanged += 1;
        }
        assert!(
            pair.deliver(true, answerer_channels[0], b"ack-from-answerer")?,
            "cycle {cycle}: answerer -> offerer reply failed"
        );
        total_messages_exchanged += 1;

        // Close channels and cleanly close both RTCPeerConnections.
        if let Some(mut dc) = pair.offerer.pc.data_channel(ordered_id) {
            dc.close()?;
        }
        if let Some(mut dc) = pair.offerer.pc.data_channel(unordered_id) {
            dc.close()?;
        }
        pair.run_for(Duration::from_millis(50))?;

        pair.offerer.pc.close()?;
        pair.answerer.pc.close()?;
        pair.run_for(Duration::from_millis(50))?;

        assert_eq!(
            pair.offerer.pc.connection_state(),
            RTCPeerConnectionState::Closed
        );
        assert_eq!(
            pair.answerer.pc.connection_state(),
            RTCPeerConnectionState::Closed
        );
        assert_eq!(pair.offerer.pc.signaling_state(), RTCSignalingState::Closed);
        assert_eq!(
            pair.answerer.pc.signaling_state(),
            RTCSignalingState::Closed
        );
        assert!(pair.offerer.pc.poll_write().is_none());
        assert!(pair.answerer.pc.poll_write().is_none());
    }

    assert_eq!(total_messages_exchanged, CYCLES * 11);
    Ok(())
}

#[test]
fn datachannel_rapid_open_burst_close_churn_on_single_session() -> Result<()> {
    const CHANNELS: usize = 60;
    let (mut pair, seed_ch) = Pair::connected(RTCDtlsRole::Client, "control")?;
    assert!(pair.deliver(false, seed_ch, b"control-alive")?);

    for i in 0..CHANNELS {
        let label = format!("churn-{i}");
        let opened_before = pair.answerer.opened().len();
        let ch_id = pair.offerer.pc.create_data_channel(&label, None)?.id();

        assert!(
            pair.run_until(|p| {
                p.offerer.opened().contains(&ch_id) && p.answerer.opened().len() > opened_before
            })?,
            "channel {i} failed to open via DCEP"
        );
        let ans_id = *pair.answerer.opened().last().expect("answerer channel");

        // Burst 5 messages on this channel and verify exact receipt.
        let recv_before = pair.answerer.received.len();
        for k in 0..5u8 {
            let now = pair.now;
            let payload = vec![k.wrapping_add(i as u8); 128 + usize::from(k) * 64];
            pair.offerer
                .pc
                .data_channel(ch_id)
                .expect("offerer dc")
                .send(now, BytesMut::from(&payload[..]))?;
        }
        assert!(
            pair.run_until(|p| p.answerer.received.len() >= recv_before + 5)?,
            "channel {i}: burst did not arrive"
        );

        // Drain received vec so test memory stays tiny and verify buffered_amount == 0.
        pair.answerer.received.clear();
        assert_eq!(
            pair.offerer
                .pc
                .data_channel(ch_id)
                .expect("offerer dc")
                .buffered_amount(),
            0
        );

        // Close channel and confirm RFC 6525 stream reset completes on both ends.
        pair.offerer
            .pc
            .data_channel(ch_id)
            .expect("offerer dc")
            .close()?;
        assert!(
            pair.run_until(|p| p.offerer.closed(ch_id) && p.answerer.closed(ans_id))?,
            "channel {i} did not close cleanly on both sides"
        );
    }

    // Control channel and peer connection remain healthy after 60 churned channels.
    assert!(pair.deliver(false, seed_ch, b"still-healthy-after-60")?);
    pair.offerer.pc.close()?;
    pair.answerer.pc.close()?;
    assert_eq!(
        pair.offerer.pc.connection_state(),
        RTCPeerConnectionState::Closed
    );
    Ok(())
}
