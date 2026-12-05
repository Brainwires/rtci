//! When a lost packet is asked for, how often, and when the receiver gives up (RFC 4585
//! 6.2.1, RFC 4588 6.3 and Appendix A), and how long the sender keeps a packet to answer
//! with (`rtx-time`, RFC 4588 8.1).

use rtci_interceptor::{
    Attribute, AttributedPacket, Interceptor, NACK_SUGGESTED_MAX_NACKS_PER_PACKET,
    NACK_SUGGESTED_MAX_PACKET_AGE, NackControl, NackGeneratorBuilder, NackResponderBuilder, Packet,
    RTCPFeedback, Registry, RtcpSessionEvent, Slot, StreamInfo, TaggedPacket,
};
use rtcp::transport_feedbacks::transport_layer_nack::{NackPair, TransportLayerNack};
use sansio::Protocol;
use shared::TransportContext;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SSRC: u32 = 0x1234;
const TICK: Duration = Duration::from_millis(100);

fn stream_info() -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        clock_rate: 90000,
        mime_type: "video/VP8".to_string(),
        payload_type: 96,
        rtcp_feedback: vec![RTCPFeedback {
            typ: "nack".to_string(),
            parameter: String::new(),
        }],
        ..Default::default()
    }
}

fn rtp(now: Instant, sequence_number: u16) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                payload_type: 96,
                sequence_number,
                ssrc: SSRC,
                ..Default::default()
            },
            payload: vec![0u8; 10].into(),
        })),
    }
}

fn generator(builder: NackGeneratorBuilder) -> impl Interceptor {
    let mut chain = Registry::new()
        .with(Slot::NackGenerator, builder.build())
        .build();
    chain.bind_remote_stream(&stream_info());
    chain
}

/// Receives 1 and 3 at `base` (2 is missing) and returns whether 2 was asked for at once, on
/// the packet that revealed the gap (RFC 4585 3.5.2), then for each of `ticks` NACK cycles.
fn requests(chain: &mut impl Interceptor, base: Instant, ticks: u32) -> Vec<bool> {
    chain.handle_read(rtp(base, 1)).unwrap();
    chain.handle_read(rtp(base, 3)).unwrap();
    while chain.poll_read().is_some() {}
    let mut asked = vec![written_nacks(chain).contains(&2)];
    asked.extend(cycles(chain, base, 1..=ticks));
    asked
}

/// The sequence numbers the NACKs waiting for `poll_write` ask for (of [`SSRC`]).
fn written_nacks(chain: &mut impl Interceptor) -> Vec<u16> {
    let mut asked = vec![];
    while let Some(tagged) = chain.poll_write() {
        if let Packet::Rtcp(packets) = tagged.message.packet {
            for packet in packets {
                if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                    assert_eq!(SSRC, nack.media_ssrc);
                    asked.extend(nack.nacks.iter().flat_map(|p| p.packet_list()));
                }
            }
        }
    }
    asked
}

fn cycles(
    chain: &mut impl Interceptor,
    base: Instant,
    ticks: std::ops::RangeInclusive<u32>,
) -> Vec<bool> {
    ticks
        .map(|tick| {
            chain.handle_timeout(base + TICK * tick).unwrap();
            let mut asked = false;
            while let Some(tagged) = chain.poll_write() {
                if let Packet::Rtcp(packets) = tagged.message.packet {
                    for packet in packets {
                        if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                            assert_eq!(SSRC, nack.media_ssrc);
                            asked |= nack.nacks.iter().any(|p| p.packet_list().contains(&2));
                        }
                    }
                }
            }
            asked
        })
        .collect()
}

fn count(asked: &[bool]) -> usize {
    asked.iter().filter(|asked| **asked).count()
}

/// RFC 4588 Appendix A: a receiver may limit how often it asks for one packet. With a limit
/// of ten requests (`NACK_SUGGESTED_MAX_NACKS_PER_PACKET`; libwebrtc's is 100), it gives the
/// packet up after the tenth: the one made at once and nine cycles' (a round trip apart, the
/// 100 ms assumed before one is measured).
#[test]
fn a_lost_packet_is_asked_for_ten_times_then_given_up() {
    let mut chain = generator(
        NackGeneratorBuilder::new().with_max_nacks_per_packet(NACK_SUGGESTED_MAX_NACKS_PER_PACKET),
    );
    let asked = requests(&mut chain, Instant::now(), 50);
    assert_eq!(10, count(&asked));
    assert!(asked[..10].iter().all(|asked| *asked));
}

/// RFC 4588 6.3: a retransmission is asked for only while it can be of use, as long as the
/// application says: here half a second, then two seconds.
#[test]
fn a_lost_packet_is_not_asked_for_past_its_age() {
    let mut chain = generator(
        NackGeneratorBuilder::new()
            .with_max_nacks_per_packet(0)
            .with_max_packet_age(Some(Duration::from_millis(500))),
    );
    let asked = requests(&mut chain, Instant::now(), 50);
    // Found missing at once, asked for then and for the half second after.
    assert_eq!(6, count(&asked));
    assert!(asked[..6].iter().all(|asked| *asked));

    let mut chain = generator(
        NackGeneratorBuilder::new().with_max_packet_age(Some(NACK_SUGGESTED_MAX_PACKET_AGE)),
    );
    let asked = requests(&mut chain, Instant::now(), 50);
    assert_eq!(21, count(&asked), "two seconds");
}

/// By default a lost packet is asked for, a round trip after each request, for as long as it
/// is missing: the interceptor does not know how long the application waits for it (RFC 4588
/// 6.3), and a packet given up while the application still waits leaves its picture frozen
/// (`tests/capacity_cap_video_rtc2rtc.rs`).
#[test]
fn by_default_a_lost_packet_is_asked_for_while_it_is_missing() {
    let mut chain = generator(NackGeneratorBuilder::new());
    let asked = requests(&mut chain, Instant::now(), 50);
    // At once, then at each cycle: a round trip (100 ms assumed) after the last request.
    assert_eq!(51, count(&asked));
}

/// The limits can be lifted: the request repeats for as long as the packet is missing.
#[test]
fn without_limits_the_request_repeats() {
    let mut chain = generator(
        NackGeneratorBuilder::new()
            .with_max_nacks_per_packet(0)
            .with_max_packet_age(None),
    );
    assert_eq!(51, count(&requests(&mut chain, Instant::now(), 50)));
}

/// RFC 4588 6.3: "the timer value shall be based on the observed round-trip time": a packet
/// is not asked for again before a retransmission could have arrived.
#[test]
fn a_repeated_request_waits_for_a_round_trip() {
    let mut chain = generator(
        NackGeneratorBuilder::new()
            .with_max_nacks_per_packet(0)
            .with_max_packet_age(None)
            .with_round_trip_time(Duration::from_millis(250)),
    );
    // At once, then at the first cycle 250 ms after each request.
    let asked = requests(&mut chain, Instant::now(), 9);
    assert_eq!(
        vec![
            true, false, false, true, false, false, true, false, false, true
        ],
        asked
    );
}

/// The round-trip time the RTCP session measures reaches the generator.
#[test]
fn the_measured_round_trip_time_paces_the_requests() {
    let mut chain = generator(
        NackGeneratorBuilder::new()
            .with_max_nacks_per_packet(0)
            .with_max_packet_age(None),
    );
    let base = Instant::now();
    // Before a measurement, the 100 ms assumed (`NACK_DEFAULT_ROUND_TRIP_TIME`).
    let asked = requests(&mut chain, base, 3);
    assert_eq!(vec![true, true, true, true], asked);

    chain
        .handle_read(TaggedPacket {
            now: base + TICK * 3,
            transport: TransportContext::default(),
            message: AttributedPacket::new(Packet::Rtcp(vec![])).with(Attribute::Custom(Arc::new(
                RtcpSessionEvent::RoundTripTime {
                    ssrc: 1,
                    rtt: Duration::from_millis(250),
                },
            ))),
        })
        .unwrap();
    while chain.poll_read().is_some() {}

    // Last asked at cycle 3: again at 6 and 9.
    let asked = cycles(&mut chain, base, 4..=9);
    assert_eq!(vec![false, false, true, false, false, true], asked);
}

/// RFC 4588 6.3: the first request is delayed to allow for reordering.
#[test]
fn the_first_request_waits_out_the_reordering_allowance() {
    let builder = || {
        NackGeneratorBuilder::new()
            .with_max_packet_age(None)
            .with_reorder_delay(Duration::from_millis(150))
    };
    let mut chain = generator(builder());
    let asked = requests(&mut chain, Instant::now(), 4);
    // Missing from the start, not asked for at once nor at the first cycle; 200 ms old at the
    // second.
    assert_eq!(vec![false, false, true, true, true], asked);

    // A packet that was only late is never asked for.
    let mut chain = generator(builder());
    let base = Instant::now();
    assert_eq!(vec![false, false], requests(&mut chain, base, 1));
    chain
        .handle_read(rtp(base + Duration::from_millis(150), 2))
        .unwrap();
    while chain.poll_read().is_some() {}
    assert_eq!(0, count(&cycles(&mut chain, base, 2..=10)));
}

/// RFC 4588 8.1: `rtx-time` is how long the sender keeps a packet for retransmission. A
/// configured one is how old a packet may be and still be repaired, shorter or longer than the
/// responder's own repair age (two seconds by default, `with_max_repair_age`), which is the
/// bound only where no `rtx-time` is set; with neither a packet is repaired for as long as
/// the buffer holds it.
#[test]
fn a_packet_past_rtx_time_is_not_retransmitted() {
    let answered = |builder: NackResponderBuilder, nack_after: Duration| {
        let mut chain = Registry::new()
            .with(Slot::NackResponder, builder.build())
            .build();
        chain.bind_local_stream(&stream_info());
        let base = Instant::now();
        chain.handle_write(rtp(base, 5)).unwrap();
        while chain.poll_write().is_some() {}

        chain
            .handle_read(TaggedPacket {
                now: base + nack_after,
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(TransportLayerNack {
                    sender_ssrc: 1,
                    media_ssrc: SSRC,
                    nacks: vec![NackPair {
                        packet_id: 5,
                        lost_packets: 0,
                    }],
                })])),
            })
            .unwrap();
        while chain.poll_read().is_some() {}
        std::iter::from_fn(|| chain.poll_write())
            .filter(|tagged| matches!(tagged.message.packet, Packet::Rtp(_)))
            .count()
    };

    let retransmitted = |max_packet_age: Option<Duration>, nack_after: Duration| {
        answered(
            NackResponderBuilder::new().with_max_packet_age(max_packet_age),
            nack_after,
        )
    };
    let rtx_time = Some(Duration::from_millis(500));
    assert_eq!(1, retransmitted(rtx_time, Duration::from_millis(400)));
    assert_eq!(0, retransmitted(rtx_time, Duration::from_millis(600)));
    // Longer than the repair age: the `rtx-time` is the bound.
    let rtx_time = Some(Duration::from_secs(5));
    assert_eq!(1, retransmitted(rtx_time, Duration::from_secs(4)));
    assert_eq!(0, retransmitted(rtx_time, Duration::from_secs(6)));
    // No `rtx-time`: the repair age; and with that off too, the buffer.
    assert_eq!(1, retransmitted(None, Duration::from_millis(1_900)));
    assert_eq!(0, retransmitted(None, Duration::from_millis(2_100)));
    assert_eq!(
        1,
        answered(
            NackResponderBuilder::new().with_max_repair_age(None),
            Duration::from_secs(60)
        )
    );
}

/// The sequence numbers each NACK cycle at `base + TICK * tick` asked for.
fn asked_at(
    chain: &mut impl Interceptor,
    base: Instant,
    ticks: std::ops::RangeInclusive<u32>,
) -> Vec<Vec<u16>> {
    ticks
        .map(|tick| {
            chain.handle_timeout(base + TICK * tick).unwrap();
            let mut asked = vec![];
            while let Some(tagged) = chain.poll_write() {
                if let Packet::Rtcp(packets) = tagged.message.packet {
                    for packet in packets {
                        if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                            asked.extend(nack.nacks.iter().flat_map(|p| p.packet_list()));
                        }
                    }
                }
            }
            asked
        })
        .collect()
}

/// RFC 4588 6.3: the first request is delayed "to allow for reordering". The generator learns
/// how much a stream reorders: after 2 came 60 ms behind 3, a later gap (5) is not asked for
/// when it is found, only once 75 ms (60 ms and a quarter) have passed since; a packet that the
/// path only reordered is then never asked for. Without that history (a fresh generator), a
/// gap is asked for at once. The stream has RTX: 2, asked for at once, still counts as
/// reordered when it comes unrepaired (its retransmission would come as one).
#[test]
fn a_stream_that_reorders_has_its_gaps_asked_for_after_its_reordering() {
    let builder = || NackGeneratorBuilder::new().with_max_packet_age(None);

    let base = Instant::now();
    let mut chain = generator_rtx(builder());
    chain.handle_read(rtp(base, 1)).unwrap();
    chain.handle_read(rtp(base, 3)).unwrap();
    while chain.poll_read().is_some() {}
    assert_eq!(vec![2], written_nacks(&mut chain), "no history: at once");
    chain
        .handle_read(rtp(base + Duration::from_millis(60), 2))
        .unwrap();
    while chain.poll_read().is_some() {}
    assert_eq!(vec![Vec::<u16>::new()], asked_at(&mut chain, base, 1..=1));
    for seq in [4, 6] {
        chain
            .handle_read(rtp(base + Duration::from_millis(150), seq))
            .unwrap();
    }
    while chain.poll_read().is_some() {}
    assert!(written_nacks(&mut chain).is_empty(), "5 is held back");
    // Found missing at 150 ms, due at 225 ms: asked for at the first look after (300 ms).
    assert_eq!(
        vec![vec![], vec![5]],
        asked_at(&mut chain, base, 2..=3),
        "the learned allowance holds the first request back"
    );

    // The retransmission of 5 arrives (it says nothing about reordering).
    chain
        .handle_read(retransmitted(rtp(base + Duration::from_millis(310), 5)))
        .unwrap();
    // A late packet within the allowance is never asked for.
    chain
        .handle_read(rtp(base + Duration::from_millis(350), 7))
        .unwrap();
    chain
        .handle_read(rtp(base + Duration::from_millis(350), 9))
        .unwrap();
    while chain.poll_read().is_some() {}
    assert!(written_nacks(&mut chain).is_empty(), "8 is held back");
    assert_eq!(vec![Vec::<u16>::new()], asked_at(&mut chain, base, 4..=4));
    chain
        .handle_read(rtp(base + Duration::from_millis(420), 8))
        .unwrap();
    while chain.poll_read().is_some() {}
    let later: Vec<u16> = asked_at(&mut chain, base, 5..=8)
        .into_iter()
        .flatten()
        .collect();
    assert!(!later.contains(&8), "8 came 70 ms late: {later:?}");

    // Without reordering seen, a gap is asked for at once.
    let mut chain = generator_rtx(builder());
    for seq in [4, 6] {
        chain.handle_read(rtp(base, seq)).unwrap();
    }
    while chain.poll_read().is_some() {}
    assert_eq!(vec![5], written_nacks(&mut chain));
}

/// The RTX payload type of [`stream_info_rtx`].
const RTX_PAYLOAD_TYPE: u8 = 97;

/// [`stream_info`] with an RTX stream (RFC 4588).
fn stream_info_rtx() -> StreamInfo {
    StreamInfo {
        ssrc_rtx: Some(0x5678),
        payload_type_rtx: Some(RTX_PAYLOAD_TYPE),
        ..stream_info()
    }
}

fn generator_rtx(builder: NackGeneratorBuilder) -> impl Interceptor {
    generator_for(builder, stream_info_rtx())
}

fn generator_for(builder: NackGeneratorBuilder, info: StreamInfo) -> impl Interceptor {
    let mut chain = Registry::new()
        .with(Slot::NackGenerator, builder.build())
        .build();
    chain.bind_remote_stream(&info);
    chain
}

/// `packet` as the peer connection hands a retransmission to the chain: rewritten from RTX
/// into the original, with what it was on the wire (`Attribute::Retransmitted`).
fn retransmitted(mut packet: TaggedPacket) -> TaggedPacket {
    let Packet::Rtp(ref rtp) = packet.message.packet else {
        unreachable!("an RTP packet")
    };
    let sequence_number = rtp.header.sequence_number;
    packet.message.add(Attribute::Retransmitted {
        ssrc: 0x5678,
        sequence_number: sequence_number.wrapping_add(1000),
    });
    packet
}

/// How a retransmission reaches the generator in [`the_next_loss_after_a_late_retransmission`].
#[derive(Clone, Copy, Debug)]
enum Repair {
    /// Rewritten from RTX before the chain (`Attribute::Retransmitted`), as the peer
    /// connection hands it on.
    Rewritten,
    /// Still on the RTX payload type, on the media SSRC.
    OnRtxPayloadType,
    /// The original packet again, on a stream without RTX.
    Original,
}

/// The sequence ParolNet's deterministic simulation found (run 47500210344: NACKs at 5 to 9
/// a second, then none for ten seconds, every loss a PLI). A video stream, a packet every
/// 20 ms; 2 is lost and asked for at once; the receiving application gives it up 300 ms
/// later (its sample builder's bound) and moves its horizon past it (`NackControl::Horizon`),
/// so the generator stops asking for it; then its retransmission arrives, 300 ms after its gap
/// opened. Returns what the generator asked for at once on the packet that revealed the next
/// loss (40, missing when 41 arrives).
///
/// RFC 4588 6.3 delays a first request "to allow for reordering", the path's. A retransmission
/// is not the path reordering: counted as a packet 300 ms late, it gave the stream an
/// allowance of 375 ms, longer than the application waits, and no gap was asked for until it
/// aged out of the ten-second window.
fn the_next_loss_after_a_late_retransmission(repair: Repair) -> Vec<u16> {
    let builder = NackGeneratorBuilder::new().with_max_packet_age(None);
    let info = match repair {
        Repair::Original => stream_info(),
        Repair::Rewritten | Repair::OnRtxPayloadType => stream_info_rtx(),
    };
    let mut chain = generator_for(builder, info);
    let base = Instant::now();
    let at = |seq: u16| base + Duration::from_millis(20) * u32::from(seq);
    let mut asked_for_two = 0;
    let mut given_up = false;
    let mut count_two = |asked: Vec<u16>, given_up: bool| {
        let two = asked.iter().filter(|&&asked| asked == 2).count();
        assert!(
            !(given_up && two > 0),
            "{repair:?}: 2 asked for after it was given up"
        );
        asked_for_two += two;
        asked
    };
    for seq in 1..=41u16 {
        let now = at(seq);
        chain.handle_timeout(now).unwrap();
        let asked = count_two(written_nacks(&mut chain), given_up);
        assert!(
            asked.iter().all(|&asked| asked == 2),
            "{repair:?}: {asked:?}"
        );
        if seq == 2 || seq == 40 {
            continue;
        }
        if seq == 17 {
            // 300 ms after the gap opened (at 3): the application gives 2 up.
            chain
                .handle_write(
                    NackControl::Horizon {
                        media_ssrc: SSRC,
                        oldest_useful: Some(3),
                    }
                    .into_packet(now),
                )
                .unwrap();
            // Only the carrier goes on.
            assert!(written_nacks(&mut chain).is_empty());
            given_up = true;
        }
        if seq == 18 {
            // The retransmission of 2 arrives, 300 ms after its gap opened.
            let late = match repair {
                Repair::Rewritten => retransmitted(rtp(now, 2)),
                Repair::OnRtxPayloadType => {
                    let mut packet = rtp(now, 2);
                    if let Packet::Rtp(ref mut rtp) = packet.message.packet {
                        rtp.header.payload_type = RTX_PAYLOAD_TYPE;
                    }
                    packet
                }
                Repair::Original => rtp(now, 2),
            };
            chain.handle_read(late).unwrap();
            while chain.poll_read().is_some() {}
        }
        chain.handle_read(rtp(now, seq)).unwrap();
        while chain.poll_read().is_some() {}
        let asked = written_nacks(&mut chain);
        if seq == 41 {
            drop(count_two);
            assert!(asked_for_two > 0, "{repair:?}: 2 was asked for");
            return asked;
        }
        // 2 is asked for when 3 reveals its gap; nothing else is missing.
        let asked = count_two(asked, given_up);
        assert!(
            asked.iter().all(|&asked| asked == 2),
            "{repair:?}: {asked:?}"
        );
    }
    unreachable!()
}

/// A retransmission that arrives after the application gave its packet up is not taken for
/// the path's reordering: the allowance stays as it was (none), and the next loss is asked
/// for at once, whichever way the retransmission came.
#[test]
fn a_retransmission_after_the_gap_was_given_up_leaves_the_allowance_alone() {
    for repair in [
        Repair::Rewritten,
        Repair::OnRtxPayloadType,
        Repair::Original,
    ] {
        assert_eq!(
            vec![40],
            the_next_loss_after_a_late_retransmission(repair),
            "{repair:?}: the next loss is asked for when it is found"
        );
    }
}

/// RFC 4585 3.5.2: feedback for an event is sent early. A gap is asked for on the packet that
/// reveals it, not at the next look (here a second away), and the NACK is due at once for a
/// driver that sleeps until `poll_timeout`.
#[test]
fn a_gap_is_asked_for_on_the_packet_that_reveals_it() {
    let mut chain = generator(NackGeneratorBuilder::new().with_interval(Duration::from_secs(1)));
    let base = Instant::now();
    chain.handle_read(rtp(base, 1)).unwrap();
    while chain.poll_read().is_some() {}
    assert!(written_nacks(&mut chain).is_empty());
    chain
        .handle_read(rtp(base + Duration::from_millis(20), 4))
        .unwrap();
    while chain.poll_read().is_some() {}
    assert!(
        chain
            .poll_timeout()
            .is_some_and(|due| due <= base + Duration::from_millis(20)),
        "the NACK is due at once"
    );
    assert_eq!(vec![2, 3], written_nacks(&mut chain));
    // In order, nothing more is missing: nothing is asked for.
    chain
        .handle_read(rtp(base + Duration::from_millis(40), 5))
        .unwrap();
    while chain.poll_read().is_some() {}
    assert!(written_nacks(&mut chain).is_empty());
}

/// A first request held back by the reordering allowance leaves the moment the allowance has
/// passed: the generator asks to be woken then, not at its next look.
#[test]
fn a_held_back_first_request_leaves_when_the_allowance_has_passed() {
    let mut chain = generator(
        NackGeneratorBuilder::new()
            .with_interval(Duration::from_secs(1))
            .with_reorder_delay(Duration::from_millis(150)),
    );
    let base = Instant::now();
    chain.handle_read(rtp(base, 1)).unwrap();
    chain.handle_read(rtp(base, 3)).unwrap();
    while chain.poll_read().is_some() {}
    assert!(written_nacks(&mut chain).is_empty());
    assert_eq!(
        Some(base + Duration::from_millis(150)),
        chain.poll_timeout()
    );
    chain
        .handle_timeout(base + Duration::from_millis(149))
        .unwrap();
    assert!(written_nacks(&mut chain).is_empty());
    chain
        .handle_timeout(base + Duration::from_millis(150))
        .unwrap();
    assert_eq!(vec![2], written_nacks(&mut chain));
}

/// `rtp` with an RTP timestamp.
fn rtp_at(now: Instant, sequence_number: u16, timestamp: u32) -> TaggedPacket {
    let mut packet = rtp(now, sequence_number);
    if let Packet::Rtp(ref mut rtp) = packet.message.packet {
        rtp.header.timestamp = timestamp;
    }
    packet
}

/// When the asked-for packets are, after `base`, by `step` (20 ms looks).
fn asked_times(
    chain: &mut impl Interceptor,
    from: Instant,
    to: Instant,
    seq: u16,
) -> Vec<Duration> {
    let mut times = vec![];
    let mut now = from;
    while now <= to {
        chain.handle_timeout(now).unwrap();
        if written_nacks(chain).contains(&seq) {
            times.push(now - from);
        }
        now += Duration::from_millis(20);
    }
    times
}

/// RFC 4588 6.3: the time before a packet is asked for again "shall be based on the observed
/// round-trip time". The RTCP session measured 20 ms before a queue built up; the stream's
/// packets now arrive 200 ms later than their timestamps say they would (RFC 3550 A.8's
/// relative transit), and a repair goes through the same queue. So the lost packet, asked for
/// at once, is asked for again only after 220 ms, not 20 ms after (which only put repeats
/// into the queue behind the first repair: the capacity instrument's `rtx` figure, almost all
/// of the extra retransmissions dropped at the full queue).
#[test]
fn a_repeated_request_waits_for_the_queue_the_stream_shows() {
    let mut chain = generator(
        NackGeneratorBuilder::new()
            .with_max_packet_age(None)
            .with_round_trip_time(Duration::from_millis(20)),
    );
    let base = Instant::now();
    let ms = |ms: u64| Duration::from_millis(ms);
    // 50 packets a second, 20 ms of 90 kHz apart; the last ten come 20 ms later each.
    for seq in 1..=20u16 {
        let late = u64::from(seq.saturating_sub(10)) * 20;
        chain
            .handle_read(rtp_at(
                base + ms(20 * u64::from(seq) + late),
                seq,
                u32::from(seq) * 1800,
            ))
            .unwrap();
    }
    while chain.poll_read().is_some() {}
    while chain.poll_write().is_some() {}
    // 21 is lost; 22 comes 200 ms late, as the last did.
    let at = base + ms(20 * 22 + 200);
    chain.handle_read(rtp_at(at, 22, 22 * 1800)).unwrap();
    while chain.poll_read().is_some() {}
    assert_eq!(vec![21], written_nacks(&mut chain), "asked for at once");
    let again = asked_times(&mut chain, at + ms(20), at + ms(500), 21);
    let first = again.first().copied().expect("asked for again");
    assert!(
        first + ms(20) >= ms(220),
        "not before the queue's 200 ms and the round trip: {again:?}"
    );
    assert!(first + ms(20) <= ms(240), "but then: {again:?}");
}
