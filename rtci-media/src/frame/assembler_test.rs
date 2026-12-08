//! Frame assembly under reordering, loss and repair, in virtual time.

use std::time::{Duration, Instant};

use bytes::Bytes;
use rtp::header::Header;
use rtp::packet::Packet;

use super::frame_test::{h264_unit, pattern, vp8_frame, wire};
use super::*;

const MS: Duration = Duration::from_millis(1);

/// VP8 frames of about three packets each; a key frame where `keys` says.
fn vp8_stream(count: u32, keys: &[u32]) -> Vec<Vec<Packet>> {
    let mut packetizer = FramePacketizer::new(
        FrameCodec::Vp8,
        PacketizerConfig::new(0xabc, 96)
            .with_start(100, 0)
            .with_mtu(300)
            .with_vp8_ignore_partitions(true),
    );
    (0..count)
        .map(|i| {
            let key = keys.contains(&i);
            packetizer
                .packetize(
                    &EncodedFrame::new(vp8_frame(key, 700, i as u8), i * 3000).with_keyframe(key),
                )
                .unwrap()
        })
        .collect()
}

fn drain(assembler: &mut FrameAssembler) -> Vec<ReceivedFrame> {
    std::iter::from_fn(|| assembler.poll_frame()).collect()
}

fn push_all(assembler: &mut FrameAssembler, at: Instant, packets: &[Packet]) -> Vec<ReceivedFrame> {
    let mut frames = vec![];
    for p in packets {
        assembler.push(at, wire(p));
        frames.extend(drain(assembler));
    }
    frames
}

fn timestamps(frames: &[ReceivedFrame]) -> Vec<u32> {
    frames.iter().map(|f| f.rtp_timestamp).collect()
}

#[test]
fn reordered_packets_make_whole_frames_in_order() {
    let stream = vp8_stream(6, &[0]);
    assert!(stream.iter().all(|f| f.len() == 3));
    // The first frame in order, then every run of four packets reversed: frames complete out
    // of order, and later frames' packets arrive before earlier ones'.
    let mut order: Vec<Packet> = stream[0].clone();
    let rest: Vec<Packet> = stream[1..].iter().flatten().cloned().collect();
    for chunk in rest.chunks(4) {
        order.extend(chunk.iter().rev().cloned());
    }
    let t0 = Instant::now();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    let mut frames = vec![];
    for (i, p) in order.iter().enumerate() {
        assembler.push(t0 + MS * i as u32, wire(p));
        frames.extend(drain(&mut assembler));
    }
    assert_eq!(
        timestamps(&frames),
        vec![0, 3000, 6000, 9000, 12_000, 15_000]
    );
    let stats = assembler.stats();
    assert_eq!(stats.frames_delivered, 6);
    assert_eq!((stats.packets_late, stats.packets_given_up), (0, 0));
    assert!(assembler.poll_key_frame_request().is_none());
    assert!(assembler.is_empty());
    assert_eq!(assembler.poll_timeout(), None);
}

#[test]
fn a_gap_is_waited_for_and_a_retransmission_fills_it() {
    let stream = vp8_stream(5, &[0]);
    let lost = stream[2][1].clone();
    let t0 = Instant::now();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    let mut packets: Vec<Packet> = stream.iter().flatten().cloned().collect();
    packets.retain(|p| p.header.sequence_number != lost.header.sequence_number);
    let frames = push_all(&mut assembler, t0, &packets);
    // Frames 0 and 1; frame 2 has a hole, and 3 and 4 wait behind it.
    assert_eq!(timestamps(&frames), vec![0, 3000]);
    assert_eq!(assembler.repair_wait(), MS * 200);
    assert_eq!(assembler.poll_timeout(), Some(t0 + MS * 200));
    // Not given up before the wait is over.
    assembler.handle_timeout(t0 + MS * 199);
    assert!(drain(&mut assembler).is_empty());
    // The retransmission (NACK, RFC 4588) arrives in time.
    assembler.push(t0 + MS * 150, wire(&lost));
    let frames = drain(&mut assembler);
    assert_eq!(timestamps(&frames), vec![6000, 9000, 12_000]);
    assert!(frames.iter().all(|f| !f.follows_loss));
    assert_eq!(assembler.stats().packets_given_up, 0);
    assert!(assembler.poll_key_frame_request().is_none());
    assert_eq!(assembler.poll_timeout(), None);
}

#[test]
fn a_gap_given_up_drops_frames_until_a_key_frame_and_asks_for_one() {
    // Frames 0 and 5 are key frames; a packet of frame 2 never arrives.
    let stream = vp8_stream(6, &[0, 5]);
    let lost = stream[2][1].header.sequence_number;
    let t0 = Instant::now();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    let before: Vec<Packet> = stream[..5]
        .iter()
        .flatten()
        .filter(|p| p.header.sequence_number != lost)
        .cloned()
        .collect();
    let frames = push_all(&mut assembler, t0, &before);
    assert_eq!(timestamps(&frames), vec![0, 3000]);

    // The wait is over: frame 2 is broken, and frames 3 and 4 predict from it.
    let given_up = t0 + MS * 200;
    assert_eq!(assembler.poll_timeout(), Some(given_up));
    assembler.handle_timeout(given_up);
    assert!(drain(&mut assembler).is_empty());
    assert!(assembler.waiting_for_key_frame());
    let request = assembler
        .poll_key_frame_request()
        .expect("a key-frame request");
    assert_eq!(request.ssrc, 0xabc);
    assert_eq!(request.reason, KeyFrameReason::Loss);
    let stats = assembler.stats().clone();
    // The lost packet and frame 2's two others; frames 3 and 4 complete but undecodable.
    assert_eq!(stats.packets_given_up, 3);
    assert_eq!(stats.frames_dropped, 2);

    // Repeated at the interval (500 ms before a round trip is known), not before.
    assembler.handle_timeout(given_up + MS * 499);
    assert!(assembler.poll_key_frame_request().is_none());
    assert_eq!(assembler.poll_timeout(), Some(given_up + MS * 500));
    assembler.handle_timeout(given_up + MS * 500);
    assert!(assembler.poll_key_frame_request().is_some());
    assert_eq!(assembler.stats().key_frame_requests, 2);

    // The key frame: delivered, marked as following a loss; nothing more is asked.
    let frames = push_all(&mut assembler, given_up + MS * 600, &stream[5]);
    assert_eq!(timestamps(&frames), vec![15_000]);
    assert!(frames[0].keyframe && frames[0].follows_loss);
    assert!(!assembler.waiting_for_key_frame());
    assert_eq!(assembler.poll_timeout(), None);
    assert!(assembler.poll_key_frame_request().is_none());
}

#[test]
fn the_round_trip_sets_the_waits() {
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    assert_eq!(assembler.repair_wait(), MS * 200);
    assembler.set_rtt(MS * 50);
    assert_eq!(assembler.repair_wait(), MS * 120);
    assembler.set_rtt(Duration::from_secs(3));
    assert_eq!(assembler.repair_wait(), Duration::from_secs(1));
    let fixed = FrameAssembler::new(
        FrameCodec::Vp8,
        AssemblerConfig::new().with_repair_wait(MS * 30),
    );
    assert_eq!(fixed.repair_wait(), MS * 30);
    let audio = FrameAssembler::new(FrameCodec::Opus, AssemblerConfig::new());
    assert_eq!(audio.repair_wait(), MS * 40);
}

#[test]
fn a_stream_that_starts_on_a_delta_frame_waits_for_a_key_frame() {
    let stream = vp8_stream(4, &[3]);
    let t0 = Instant::now();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    let first: Vec<Packet> = stream[..3].iter().flatten().cloned().collect();
    assert!(push_all(&mut assembler, t0, &first).is_empty());
    let request = assembler.poll_key_frame_request().expect("asked for one");
    assert_eq!(request.reason, KeyFrameReason::NoKeyFrameYet);
    assert!(
        assembler.poll_key_frame_request().is_none(),
        "one request per interval"
    );
    assert_eq!(assembler.stats().frames_dropped, 3);
    let frames = push_all(&mut assembler, t0 + MS * 100, &stream[3]);
    assert_eq!(frames.len(), 1);
    assert!(frames[0].keyframe);
    assert!(!frames[0].follows_loss, "nothing was lost");
}

#[test]
fn duplicates_and_late_packets_are_dropped() {
    let stream = vp8_stream(2, &[0]);
    let t0 = Instant::now();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    assembler.push(t0, wire(&stream[0][0]));
    assembler.push(t0, wire(&stream[0][0]));
    assert_eq!(assembler.stats().packets_duplicate, 1);
    let mut frames = push_all(&mut assembler, t0, &stream[0][1..]);
    // A copy of a packet whose frame was delivered.
    assembler.push(t0 + MS * 300, wire(&stream[0][1]));
    assert_eq!(assembler.stats().packets_late, 1);
    frames.extend(push_all(&mut assembler, t0, &stream[1]));
    assert_eq!(timestamps(&frames), vec![0, 3000]);
}

#[test]
fn audio_gaps_are_skipped_without_key_frames() {
    let mut packetizer = FramePacketizer::new(
        FrameCodec::Opus,
        PacketizerConfig::new(0x0a, 111).with_start(0, 0),
    );
    let packets: Vec<Packet> = (0..5u32)
        .map(|i| {
            packetizer
                .packetize(&EncodedFrame::new(
                    Bytes::from(pattern(60, i as u8)),
                    i * 960,
                ))
                .unwrap()
                .remove(0)
        })
        .collect();
    let t0 = Instant::now();
    let mut assembler = FrameAssembler::new(FrameCodec::Opus, AssemblerConfig::new());
    // The second packet arrives after the third; the fourth never.
    let mut frames = vec![];
    for (at, i) in [(0u32, 0usize), (20, 2), (25, 1), (60, 4)] {
        assembler.push(t0 + MS * at, wire(&packets[i]));
        frames.extend(drain(&mut assembler));
    }
    assert_eq!(timestamps(&frames), vec![0, 960, 1920]);
    assembler.handle_timeout(t0 + MS * 100);
    frames.extend(drain(&mut assembler));
    assert_eq!(timestamps(&frames), vec![0, 960, 1920, 3840]);
    assert!(frames[3].follows_loss);
    assert!(frames[..3].iter().all(|f| !f.follows_loss));
    assert!(assembler.poll_key_frame_request().is_none());
    assert_eq!(assembler.stats().packets_given_up, 1);
}

#[test]
fn padding_packets_fill_sequence_numbers() {
    let mut first = FramePacketizer::new(
        FrameCodec::Vp8,
        PacketizerConfig::new(5, 96).with_vp8_ignore_partitions(true),
    );
    let a = first
        .packetize(&EncodedFrame::new(vp8_frame(true, 500, 0), 0).with_keyframe(true))
        .unwrap();
    let next = first.next_sequence_number();
    // Two padding-only packets (what a sender probing for bandwidth writes), then a frame.
    let padding: Vec<Packet> = (0..2u16)
        .map(|i| Packet {
            header: Header {
                version: 2,
                padding: true,
                payload_type: 96,
                sequence_number: next + i,
                timestamp: 0,
                ssrc: 5,
                padding_size: 200,
                ..Default::default()
            },
            payload: Bytes::new(),
        })
        .collect();
    let mut second = FramePacketizer::new(
        FrameCodec::Vp8,
        PacketizerConfig::new(5, 96)
            .with_start(next + 2, 0)
            .with_vp8_ignore_partitions(true),
    );
    let b = second
        .packetize(&EncodedFrame::new(vp8_frame(false, 500, 1), 3000))
        .unwrap();
    let mut assembler = FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new());
    let t0 = Instant::now();
    let mut frames = push_all(&mut assembler, t0, &a);
    frames.extend(push_all(&mut assembler, t0, &padding));
    frames.extend(push_all(&mut assembler, t0, &b));
    assert_eq!(timestamps(&frames), vec![0, 3000]);
    assert_eq!(assembler.stats().packets_padding, 2);
    assert_eq!(assembler.stats().packets_given_up, 0);
}

#[test]
fn h264_finds_the_next_frame_after_losing_a_frame_start() {
    let mut packetizer = FramePacketizer::new(
        FrameCodec::H264,
        PacketizerConfig::new(0x264, 102).with_mtu(800),
    );
    let frames: Vec<Vec<Packet>> = [(true, 2000), (false, 2600), (false, 300), (true, 2000)]
        .iter()
        .enumerate()
        .map(|(i, &(key, len))| {
            packetizer
                .packetize(
                    &EncodedFrame::new(h264_unit(key, len, i as u8), i as u32 * 3000)
                        .with_keyframe(key),
                )
                .unwrap()
        })
        .collect();
    assert!(frames[1].len() >= 4);
    let t0 = Instant::now();
    let mut assembler = FrameAssembler::new(FrameCodec::H264, AssemblerConfig::new());
    // Frame 1's first packet is lost.
    let packets: Vec<Packet> = frames
        .iter()
        .enumerate()
        .flat_map(|(i, f)| f.iter().skip(usize::from(i == 1)).cloned())
        .collect();
    let mut received = push_all(&mut assembler, t0, &packets[..frames[0].len()]);
    received.extend(push_all(
        &mut assembler,
        t0 + MS,
        &packets[frames[0].len()..packets.len() - frames[3].len()],
    ));
    assert_eq!(timestamps(&received), vec![0]);
    assembler.handle_timeout(t0 + Duration::from_secs(1));
    // Frame 2 is complete but predicts from frame 1: dropped. Frame 3 is a key frame.
    assert!(drain(&mut assembler).is_empty());
    assert_eq!(assembler.stats().frames_dropped, 1);
    assert_eq!(
        assembler.stats().packets_given_up,
        frames[1].len() as u64,
        "the lost packet and the rest of its frame"
    );
    received.extend(push_all(
        &mut assembler,
        t0 + Duration::from_secs(1),
        &packets[packets.len() - frames[3].len()..],
    ));
    assert_eq!(timestamps(&received), vec![0, 9000]);
    assert!(received[1].keyframe && received[1].follows_loss);
}

#[test]
fn a_full_buffer_gives_its_gap_up_at_once() {
    let stream = vp8_stream(12, &[0]);
    let lost = stream[1][0].header.sequence_number;
    let mut assembler =
        FrameAssembler::new(FrameCodec::Vp8, AssemblerConfig::new().with_max_packets(16));
    let t0 = Instant::now();
    let packets: Vec<Packet> = stream
        .iter()
        .flatten()
        .filter(|p| p.header.sequence_number != lost)
        .cloned()
        .collect();
    let frames = push_all(&mut assembler, t0, &packets);
    // No time passed: only the buffer's size gave the gap up.
    assert_eq!(timestamps(&frames), vec![0]);
    assert!(assembler.len() <= 16);
    assert!(assembler.stats().packets_given_up >= 3);
    assert_eq!(
        assembler.poll_key_frame_request().map(|r| r.reason),
        Some(KeyFrameReason::Loss)
    );
}
