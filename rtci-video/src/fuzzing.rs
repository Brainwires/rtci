//! Entry points for stateful fuzz targets.
//!
//! [`frame_assembly`] drives one [`ReceivePipeline`] with a fuzzed packet stream: the packet
//! buffer's assembly ([`assembly`](crate::assembly)), the reference finder, the frame buffer and
//! its timing, the key-frame policy and the statistics, everything a depacketized network
//! payload reaches, with the pipeline's own clock advanced by the input. No decoder: the
//! decode outcomes come from the input too. Gated behind `cfg(fuzzing)`; not part of the
//! supported API.

use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::frame::{Codec, VideoPacket};
use crate::receive::{DecodeOutcome, ReceiveConfig, ReceivePipeline};

/// The most packets one input feeds: enough for every buffer to fill and turn over.
const MAX_PACKETS: usize = 2048;

/// Stateful target: one receive pipeline fed fuzzed packets in sequence.
///
/// The first byte picks the codec (VP8, VP9, AV1, H.264, H.265). Each packet after it is a
/// flags byte, a two-byte sequence number, a one-byte timestamp step (in units of 90 kHz / 8,
/// added to the running timestamp), a two-byte payload length and the payload:
///
/// - bit 0: the RTP marker;
/// - bit 1: 20 ms pass before the packet arrives;
/// - bit 2: a padding-only packet (the payload is dropped);
/// - bit 3: the packet is known to be a retransmission;
/// - bit 4: after it, the next picture due is decoded (a 320x240 picture, 2 ms), bit 5 set
///   makes that decode fail instead;
/// - bit 6: the pipeline's timeout handler runs;
/// - bit 7: the playout-delay extension `(min, max)` is `(0, len % 64)` tens of ms.
///
/// After every packet the key-frame request and the statistics are polled, so the policy's
/// transitions run under every arrival pattern. `start` is the clock's origin (the target's
/// `Instant::now()`; the pipeline reads no clock of its own).
pub fn frame_assembly(mut data: &[u8], start: Instant) {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    data = rest;
    let codec = match selector % 5 {
        0 => Codec::Vp8,
        1 => Codec::Vp9,
        2 => Codec::Av1,
        3 => Codec::H264,
        _ => Codec::H265,
    };
    let mut now = start;
    let mut pipeline = ReceivePipeline::new(codec, now, ReceiveConfig::default());
    let mut timestamp: u32 = 0;

    let mut packets = 0;
    while data.len() >= 6 {
        let flags = data[0];
        let sequence_number = u16::from_be_bytes([data[1], data[2]]);
        timestamp = timestamp.wrapping_add(u32::from(data[3]) * (90_000 / 8));
        let len = usize::from(u16::from_be_bytes([data[4], data[5]])).min(data.len() - 6);
        let payload = if flags & 0x04 != 0 {
            Bytes::new()
        } else {
            Bytes::copy_from_slice(&data[6..6 + len])
        };
        data = &data[6 + len..];
        packets += 1;
        if packets > MAX_PACKETS {
            break;
        }
        if flags & 0x02 != 0 {
            now += Duration::from_millis(20);
        }
        let playout_delay_ms = (flags & 0x80 != 0).then_some((0, (len % 64) as u32));
        pipeline.insert_packet(VideoPacket {
            arrival: now,
            sequence_number,
            timestamp,
            marker: flags & 0x01 != 0,
            payload_type: 96,
            ssrc: 1,
            payload,
            dependency_descriptor: None,
            playout_delay_ms,
            retransmitted: flags & 0x08 != 0,
        });
        if flags & 0x10 != 0
            && let Some(request) = pipeline.poll_frame(now)
        {
            let outcome = if flags & 0x20 != 0 {
                DecodeOutcome::Failed
            } else {
                DecodeOutcome::Decoded {
                    width: 320,
                    height: 240,
                    qp: Some(30),
                    decode_time: Duration::from_millis(2),
                    request_key_frame: false,
                }
            };
            pipeline.on_decoded(now, request.token, outcome);
            pipeline.on_rendered(now);
        }
        if flags & 0x40 != 0 {
            now = now.max(pipeline.poll_timeout(now));
            pipeline.handle_timeout(now);
        }
        let _ = pipeline.poll_key_frame_request();
        let _ = pipeline.keyframe_required();
        let _ = pipeline.nack_horizon();
        let _ = pipeline.stats(now);
    }
    let _ = pipeline.poll_timeout(now);
    let _ = pipeline.stats(now);
}
