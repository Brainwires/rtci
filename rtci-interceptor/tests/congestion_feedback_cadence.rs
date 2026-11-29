//! When the congestion control feedback generators (transport-wide feedback, RFC 8888) build
//! a report with the cadence set: the drafts' (`PerFrame`, the `StrictRfc` profile's) and
//! libwebrtc's (`SendEstimate`, the `Chrome` profile's). The default, sized to the media
//! received, is in `congestion_feedback_rate.rs` and the generators' own tests.
//!
//! draft-ietf-rmcat-gcc-02 section 3: "The RECOMMENDED feedback interval is once per received
//! video frame or at least once every 30 ms if audio-only or multi-stream. If the feedback
//! overhead needs to be limited this interval can be increased to 100 ms."
//! draft-holmer-rmcat-transport-wide-cc-extensions-01 section 3: "It is recommended that a
//! feedback message is sent for every frame received, but in cases of low uplink bandwidth it
//! is acceptable to send them less frequently".

use rtci_interceptor::{
    Attribute, AttributedPacket, CongestionControlBuilder, CongestionFeedbackCadence, Gcc,
    Interceptor, PER_FRAME_MAX_INTERVAL, Packet, RTCPFeedback, RTPHeaderExtension, Registry,
    Rfc8888Builder, RtcpBandwidthShare, SendEstimate, Slot, StreamInfo, TaggedPacket,
    TwccReceiverBuilder, TwccSenderBuilder,
};
use sansio::Protocol;
use shared::TransportContext;
use shared::marshal::Marshal;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TRANSPORT_CC_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";
const EXTENSION_ID: u8 = 5;
const AUDIO: u32 = 0x1000;
const VIDEO: u32 = 0x2000;

/// A remote stream that negotiated both feedback formats' prerequisites: the generator under
/// test picks its own.
fn stream(ssrc: u32, mime_type: &str, feedback: (&str, &str)) -> StreamInfo {
    StreamInfo {
        ssrc,
        clock_rate: 90_000,
        mime_type: mime_type.to_owned(),
        payload_type: 96,
        rtp_header_extensions: vec![RTPHeaderExtension {
            uri: TRANSPORT_CC_URI.to_owned(),
            id: u16::from(EXTENSION_ID),
        }],
        rtcp_feedback: vec![RTCPFeedback {
            typ: feedback.0.to_owned(),
            parameter: feedback.1.to_owned(),
        }],
        ..Default::default()
    }
}

const TWCC: (&str, &str) = ("transport-cc", "");
const CCFB: (&str, &str) = ("ack", "ccfb");

/// The media of a call for `seconds`: Opus every 20 ms when `audio`, and when `video` a
/// frame of three packets every `frame_interval`, the last with the marker.
struct Media {
    audio: bool,
    video: bool,
    frame_interval: Duration,
    seconds: u64,
}

struct Arrival {
    at: Duration,
    ssrc: u32,
    marker: bool,
}

impl Media {
    fn arrivals(&self) -> Vec<Arrival> {
        let end = Duration::from_secs(self.seconds);
        let mut arrivals = vec![];
        if self.audio {
            let mut at = Duration::from_millis(7);
            while at < end {
                arrivals.push(Arrival {
                    at,
                    ssrc: AUDIO,
                    marker: false,
                });
                at += Duration::from_millis(20);
            }
        }
        if self.video {
            let mut at = Duration::from_millis(11);
            while at < end {
                for part in 0..3u32 {
                    arrivals.push(Arrival {
                        at: at + Duration::from_millis(1) * part,
                        ssrc: VIDEO,
                        marker: part == 2,
                    });
                }
                at += self.frame_interval;
            }
        }
        arrivals.sort_by_key(|arrival| arrival.at);
        arrivals
    }
}

fn rtp(
    now: Instant,
    ssrc: u32,
    sequence_number: u16,
    transport: u16,
    marker: bool,
) -> TaggedPacket {
    let mut packet = rtp::Packet {
        header: rtp::header::Header {
            version: 2,
            ssrc,
            sequence_number,
            payload_type: 96,
            marker,
            ..Default::default()
        },
        payload: vec![0u8; 100].into(),
    };
    let extension = rtp::extension::transport_cc_extension::TransportCcExtension {
        transport_sequence: transport,
    };
    packet
        .header
        .set_extension(EXTENSION_ID, extension.marshal().unwrap().freeze())
        .unwrap();
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(packet)),
    }
}

/// What the RTCP session (its share of the RTCP bandwidth) or the congestion controller (its
/// estimate) attaches to a packet on its way application-ward.
fn carrier<T: Send + Sync + 'static>(now: Instant, value: T) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![]))
            .with(Attribute::Custom(Arc::new(value))),
    }
}

/// Takes what the chain wrote: the instants of its feedback packets go to `times`.
fn collect(chain: &mut impl Interceptor, epoch: Instant, times: &mut Vec<Duration>) {
    while chain.poll_read().is_some() {}
    while let Some(packet) = chain.poll_write() {
        if let Packet::Rtcp(packets) = &packet.message.packet
            && !packets.is_empty()
        {
            times.push(packet.now.duration_since(epoch));
        }
    }
}

/// Every timer of the chain due by `until`, each at its deadline.
fn timers(chain: &mut impl Interceptor, epoch: Instant, until: Instant, times: &mut Vec<Duration>) {
    while let Some(deadline) = chain.poll_timeout()
        && deadline <= until
    {
        chain.handle_timeout(deadline).unwrap();
        collect(chain, epoch, times);
    }
}

/// Runs `media` through `chain` in virtual time, every timer of the chain taken when due,
/// and returns when each feedback packet was built (since the start).
fn feedback_times(chain: &mut impl Interceptor, epoch: Instant, media: &Media) -> Vec<Duration> {
    let mut times = vec![];
    let mut sequence_numbers = [0u16; 2];
    let mut transport = 0u16;
    for arrival in media.arrivals() {
        let now = epoch + arrival.at;
        timers(chain, epoch, now, &mut times);
        let index = usize::from(arrival.ssrc == VIDEO);
        chain
            .handle_read(rtp(
                now,
                arrival.ssrc,
                sequence_numbers[index],
                transport,
                arrival.marker,
            ))
            .unwrap();
        sequence_numbers[index] = sequence_numbers[index].wrapping_add(1);
        transport = transport.wrapping_add(1);
        collect(chain, epoch, &mut times);
    }
    let end = epoch + Duration::from_secs(media.seconds);
    timers(chain, epoch, end, &mut times);
    times
}

/// The transport-wide feedback generator with the drafts' cadence.
fn per_frame_twcc() -> TwccReceiverBuilder {
    TwccReceiverBuilder::new().with_cadence(CongestionFeedbackCadence::PerFrame)
}

/// The RFC 8888 generator with the drafts' cadence.
fn per_frame_rfc8888() -> Rfc8888Builder {
    Rfc8888Builder::new().with_cadence(CongestionFeedbackCadence::PerFrame)
}

fn twcc(builder: TwccReceiverBuilder) -> impl Interceptor {
    Registry::new()
        .with(Slot::TwccReceiver, builder.build())
        .build()
}

fn rfc8888(builder: Rfc8888Builder) -> impl Interceptor {
    Registry::new().with(Slot::Rfc8888, builder.build()).build()
}

fn gaps(times: &[Duration]) -> Vec<Duration> {
    times.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

const VIDEO_ALONE: Media = Media {
    audio: false,
    video: true,
    frame_interval: Duration::from_millis(40),
    seconds: 2,
};

const AUDIO_AND_VIDEO: Media = Media {
    audio: true,
    video: true,
    frame_interval: Duration::from_millis(40),
    seconds: 2,
};

const AUDIO_ALONE: Media = Media {
    audio: true,
    video: false,
    frame_interval: Duration::from_millis(40),
    seconds: 2,
};

/// "once per received video frame": a session's one video stream at 25 frames a second gets
/// a transport-wide feedback packet as each frame ends, 25 a second, each at the instant the
/// frame's last packet arrived (11 ms + 2 ms into every 40).
#[test]
fn transport_wide_feedback_of_one_video_stream_is_sent_for_every_frame_received() {
    let mut chain = twcc(per_frame_twcc());
    chain.bind_remote_stream(&stream(VIDEO, "video/VP8", TWCC));
    let times = feedback_times(&mut chain, Instant::now(), &VIDEO_ALONE);
    assert_eq!(50, times.len(), "{times:?}");
    for (frame, at) in times.iter().enumerate() {
        assert_eq!(
            Duration::from_millis(13 + 40 * frame as u64),
            *at,
            "frame {frame}"
        );
    }
}

/// The same from the RFC 8888 generator (RFC 8888 section 4: "sending feedback once per
/// frame is an upper bound before the reporting overhead becomes excessive").
#[test]
fn rfc_8888_feedback_of_one_video_stream_is_sent_for_every_frame_received() {
    let mut chain = rfc8888(per_frame_rfc8888());
    chain.bind_remote_stream(&stream(VIDEO, "video/VP8", CCFB));
    let times = feedback_times(&mut chain, Instant::now(), &VIDEO_ALONE);
    assert_eq!(50, times.len(), "{times:?}");
    assert!(
        gaps(&times)
            .iter()
            .all(|gap| *gap == Duration::from_millis(40)),
        "{times:?}"
    );
}

/// "or at least once every 30 ms if audio-only or multi-stream": audio beside video, and
/// audio alone, are reported every 30 ms, whatever the frames do.
#[test]
fn audio_only_and_multi_stream_sessions_are_reported_every_30_ms() {
    for (media, name) in [
        (&AUDIO_AND_VIDEO, "audio and video"),
        (&AUDIO_ALONE, "audio"),
    ] {
        let mut chain = twcc(per_frame_twcc());
        chain.bind_remote_stream(&stream(AUDIO, "audio/opus", TWCC));
        if media.video {
            chain.bind_remote_stream(&stream(VIDEO, "video/VP8", TWCC));
        }
        let times = feedback_times(&mut chain, Instant::now(), media);
        assert!((65..=67).contains(&times.len()), "{name}: {}", times.len());
        assert!(
            gaps(&times)
                .iter()
                .all(|gap| *gap == Duration::from_millis(30)),
            "{name}: {times:?}"
        );

        let mut chain = rfc8888(per_frame_rfc8888());
        chain.bind_remote_stream(&stream(AUDIO, "audio/opus", CCFB));
        if media.video {
            chain.bind_remote_stream(&stream(VIDEO, "video/VP8", CCFB));
        }
        let times = feedback_times(&mut chain, Instant::now(), media);
        assert!(
            (65..=67).contains(&times.len()),
            "RFC 8888, {name}: {}",
            times.len()
        );
    }
}

/// "If the feedback overhead needs to be limited this interval can be increased to 100 ms":
/// the RTCP session says what the RTCP bandwidth gives this endpoint; where that does not
/// hold a feedback packet every 30 ms the interval is the time in which it holds one, and
/// never more than 100 ms.
#[test]
fn the_interval_is_increased_to_100_ms_where_the_rtcp_bandwidth_does_not_hold_more() {
    let epoch = Instant::now();
    // 3.8 kbit/s, an audio call's share: a feedback packet of about 100 octets fits every
    // 200 ms. The draft's ceiling holds: ten a second.
    let mut chain = twcc(per_frame_twcc());
    chain.bind_remote_stream(&stream(AUDIO, "audio/opus", TWCC));
    chain
        .handle_read(carrier(
            epoch,
            RtcpBandwidthShare {
                bits_per_second: 3_800.0,
            },
        ))
        .unwrap();
    let times = feedback_times(&mut chain, epoch, &AUDIO_ALONE);
    assert!((19..=20).contains(&times.len()), "{}", times.len());
    assert!(
        gaps(&times)
            .iter()
            .skip(1)
            .all(|gap| *gap == Duration::from_millis(100)),
        "{times:?}"
    );

    // One video stream at 25 frames a second with the same share: every third frame at
    // most (a frame ends every 40 ms, the interval is 100 ms).
    let mut chain = twcc(per_frame_twcc());
    chain.bind_remote_stream(&stream(VIDEO, "video/VP8", TWCC));
    chain
        .handle_read(carrier(
            epoch,
            RtcpBandwidthShare {
                bits_per_second: 3_800.0,
            },
        ))
        .unwrap();
    let times = feedback_times(&mut chain, epoch, &VIDEO_ALONE);
    assert!((16..=20).contains(&times.len()), "{}", times.len());
    assert!(
        gaps(&times)
            .iter()
            .skip(1)
            .all(|gap| *gap >= Duration::from_millis(100) && *gap <= Duration::from_millis(120)),
        "{times:?}"
    );
}

/// libwebrtc's cadence, the `Chrome` behaviour profile's
/// (`transport_sequence_number_feedback_generator.cc`): every 100 ms until the congestion
/// controller's estimate is known, then the time in which 5% of it holds 68 octets, between
/// 50 and 250 ms. A frame's end brings nothing.
#[test]
fn the_send_estimate_cadence_is_sized_to_five_percent_of_the_endpoints_own_estimate() {
    let builder =
        || TwccReceiverBuilder::new().with_cadence(CongestionFeedbackCadence::SendEstimate);
    let epoch = Instant::now();

    let mut chain = twcc(builder());
    chain.bind_remote_stream(&stream(VIDEO, "video/VP8", TWCC));
    let times = feedback_times(&mut chain, epoch, &VIDEO_ALONE);
    assert!(
        (19..=20).contains(&times.len()),
        "no estimate: {}",
        times.len()
    );

    for (estimate, interval_ms) in [(1_000_000.0, 50.0), (100_000.0, 108.8), (20_000.0, 250.0)] {
        let mut chain = twcc(builder());
        chain.bind_remote_stream(&stream(VIDEO, "video/VP8", TWCC));
        chain
            .handle_read(carrier(
                epoch,
                SendEstimate {
                    bits_per_second: estimate,
                },
            ))
            .unwrap();
        let times = feedback_times(&mut chain, epoch, &VIDEO_ALONE);
        let expected = 2_000.0 / interval_ms;
        assert!(
            (times.len() as f64 - expected).abs() <= 1.5,
            "{estimate}: {} against {expected}",
            times.len()
        );
    }
}

/// A fixed interval stays fixed whatever arrives.
#[test]
fn a_fixed_interval_ignores_frames_and_shares() {
    let mut chain = twcc(
        TwccReceiverBuilder::new()
            .with_adaptive_interval(false)
            .with_interval(Duration::from_millis(100)),
    );
    chain.bind_remote_stream(&stream(VIDEO, "video/VP8", TWCC));
    let times = feedback_times(&mut chain, Instant::now(), &VIDEO_ALONE);
    assert!((19..=20).contains(&times.len()), "{}", times.len());
}

/// How often a `Gcc` sender's estimator is updated when the receiver reports with `cadence`:
/// one audio stream of about 40 kbit/s (an 80-octet payload every 20 ms) for `RUN`, 20 ms each
/// way. The sender's chain is the congestion controller with the default `Gcc` and the
/// transport-wide numbering; the receiver's the transport-wide feedback generator, told the
/// share of the RTCP bandwidth a two-member audio call gives it (RFC 3550 section 6.2: 5% of
/// 32 kbit/s, halved). Returns when each feedback batch was handed to the estimator, and when
/// the last packet was sent.
fn estimator_updates(cadence: CongestionFeedbackCadence) -> (Vec<Duration>, Duration) {
    const RUN: Duration = Duration::from_secs(5);
    const ONE_WAY: Duration = Duration::from_millis(20);
    let epoch = Instant::now();
    let info = stream(AUDIO, "audio/opus", TWCC);

    let (controller, handle) = CongestionControlBuilder::new(Gcc::default()).build_with_handle();
    let mut sender = Registry::new()
        .with(Slot::CongestionControl, controller)
        .with(Slot::TwccSender, TwccSenderBuilder::new().build())
        .build();
    sender.bind_local_stream(&info);
    let mut receiver = twcc(TwccReceiverBuilder::new().with_cadence(cadence));
    receiver.bind_remote_stream(&info);
    receiver
        .handle_read(carrier(
            epoch,
            RtcpBandwidthShare {
                bits_per_second: 800.0,
            },
        ))
        .unwrap();

    let mut to_receiver: VecDeque<TaggedPacket> = VecDeque::new();
    let mut to_sender: VecDeque<TaggedPacket> = VecDeque::new();
    let mut updates = vec![];
    let mut last_sent = Duration::ZERO;
    let mut sequence_number = 0u16;
    let mut step = Duration::ZERO;
    while step <= RUN {
        let now = epoch + step;
        // Each chain's timers due by now first, so neither is handed an instant earlier than
        // one it has already seen.
        while let Some(deadline) = sender.poll_timeout()
            && deadline <= now
        {
            sender.handle_timeout(deadline).unwrap();
        }
        while let Some(deadline) = receiver.poll_timeout()
            && deadline <= now
        {
            receiver.handle_timeout(deadline).unwrap();
        }
        while let Some(mut out) = receiver.poll_write() {
            if matches!(&out.message.packet, Packet::Rtcp(packets) if !packets.is_empty()) {
                out.now += ONE_WAY;
                to_sender.push_back(out);
            }
        }
        while to_sender.front().is_some_and(|packet| packet.now <= now) {
            let packet = to_sender.pop_front().unwrap();
            let before = handle.feedback_reports();
            sender
                .handle_read(TaggedPacket {
                    now,
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(packet.message.packet),
                })
                .unwrap();
            while sender.poll_read().is_some() {}
            if handle.feedback_reports() > before {
                updates.push(step);
            }
        }
        while to_receiver.front().is_some_and(|packet| packet.now <= now) {
            let packet = to_receiver.pop_front().unwrap();
            receiver
                .handle_read(TaggedPacket {
                    now,
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(packet.message.packet),
                })
                .unwrap();
            while receiver.poll_read().is_some() {}
        }
        if step < RUN && step.as_millis() % 20 == 7 {
            let packet = rtp::Packet {
                header: rtp::header::Header {
                    version: 2,
                    ssrc: AUDIO,
                    sequence_number,
                    payload_type: 96,
                    ..Default::default()
                },
                payload: vec![0u8; 80].into(),
            };
            sequence_number = sequence_number.wrapping_add(1);
            sender
                .handle_write(TaggedPacket {
                    now,
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(Packet::Rtp(packet)),
                })
                .unwrap();
            last_sent = step;
        }
        while let Some(mut out) = sender.poll_write() {
            if matches!(out.message.packet, Packet::Rtp(_)) {
                out.now = now + ONE_WAY;
                to_receiver.push_back(out);
            }
        }
        while let Some(mut out) = receiver.poll_write() {
            if matches!(&out.message.packet, Packet::Rtcp(packets) if !packets.is_empty()) {
                out.now += ONE_WAY;
                to_sender.push_back(out);
            }
        }
        step += Duration::from_millis(1);
    }
    (updates, last_sent)
}

/// draft-ietf-rmcat-gcc-02 section 5.5: "It is RECOMMENDED that the routine to update A_hat(i)
/// is run at least once every response_time interval", where "response_time_ms = 100 +
/// rtt_ms". `Gcc` runs it (`RateController::update`, `A_hat`) on every
/// batch of per-packet feedback (`Gcc::on_reports`), so the period is the feedback's. With the
/// drafts' cadence (the setting) a report leaves at least every 100 ms however low the rate or
/// small the RTCP bandwidth: a 40 kbit/s audio stream whose RTCP share holds one report a
/// second still has its sender's estimator updated every 100 ms, inside the 140 ms
/// response_time of a 40 ms round trip. The default, sized to 5% of the media received, waits
/// 250 ms at this rate: the precondition that this is a rate where the setting is what holds
/// the clause.
#[test]
fn the_estimator_is_updated_within_every_response_time_under_the_drafts_cadence() {
    const RESPONSE_TIME: Duration = Duration::from_millis(100 + 40);
    // Delivery is stepped by 1 ms: a gap may read up to 1 ms long.
    const STEP: Duration = Duration::from_millis(1);

    let (updates, last_sent) = estimator_updates(CongestionFeedbackCadence::PerFrame);
    assert!(
        updates.len() >= 45,
        "{} updates: {updates:?}",
        updates.len()
    );
    assert!(
        updates[0] <= Duration::from_millis(7) + RESPONSE_TIME + Duration::from_millis(40),
        "first update {:?}",
        updates[0]
    );
    let longest = gaps(&updates).into_iter().max().unwrap();
    assert!(longest <= RESPONSE_TIME, "{longest:?}: {updates:?}");
    assert!(longest <= PER_FRAME_MAX_INTERVAL + STEP, "{longest:?}");
    let last = *updates.last().unwrap();
    assert!(
        last + RESPONSE_TIME >= last_sent,
        "the last update {last:?}, the last packet sent {last_sent:?}"
    );

    let (updates, _) = estimator_updates(CongestionFeedbackCadence::ReceivedMedia);
    assert!(updates.len() >= 10, "default: {} updates", updates.len());
    let longest = gaps(&updates).into_iter().max().unwrap();
    assert!(
        longest > RESPONSE_TIME,
        "default: the rate is not low enough for the test: {longest:?}: {updates:?}"
    );
}

/// RFC 8836 section 2, requirement 8c, with `TwccReceiverBuilder::with_stability_stretch`:
/// "When the channel is unstable ... backchannel feedback may be more frequent". One video
/// stream, a frame of three packets every 40 ms with no loss and no jitter: after the first
/// reports the interval is stretched (the precondition: the gaps before the loss are about
/// twice the cadence's own, over 330 ms where the cadence gives at most 250). Then a packet
/// goes missing 50 ms after a report: the report already scheduled at the stretched interval
/// comes at the cadence's own interval after the last one instead (under 300 ms), not up to
/// half a second later.
#[test]
fn with_the_stability_stretch_a_report_comes_sooner_once_a_packet_is_missing() {
    let epoch = Instant::now();
    let mut chain = Registry::new()
        .with(
            Slot::TwccReceiver,
            TwccReceiverBuilder::new()
                .with_stability_stretch(true)
                .build(),
        )
        .build();
    chain.bind_remote_stream(&stream(VIDEO, "video/VP8", TWCC));
    let packet = |now: Instant, sequence_number: u16, transport: u16, timestamp: u32, marker| {
        let mut packet = rtp(now, VIDEO, sequence_number, transport, marker);
        if let Packet::Rtp(rtp) = &mut packet.message.packet {
            rtp.header.timestamp = timestamp;
        }
        packet
    };
    let mut times = vec![];
    let (mut sequence, mut transport) = (0u16, 0u16);
    let mut lost_at = None;
    for frame in 0..100u32 {
        let at = Duration::from_millis(11 + 40 * u64::from(frame));
        let now = epoch + at;
        timers(&mut chain, epoch, now, &mut times);
        if lost_at.is_none()
            && at >= Duration::from_secs(3)
            && times
                .last()
                .is_some_and(|last| at >= *last + Duration::from_millis(50))
        {
            // One packet of this frame never arrives.
            sequence = sequence.wrapping_add(1);
            lost_at = Some(at);
        }
        for part in 0..3u32 {
            chain
                .handle_read(packet(
                    now + Duration::from_millis(u64::from(part)),
                    sequence,
                    transport,
                    frame * 3600,
                    part == 2,
                ))
                .unwrap();
            sequence = sequence.wrapping_add(1);
            transport = transport.wrapping_add(1);
            collect(&mut chain, epoch, &mut times);
        }
    }
    let lost_at = lost_at.expect("the precondition: a packet went missing");
    let before: Vec<Duration> = times.iter().copied().filter(|t| *t < lost_at).collect();
    let stretched = gaps(&before[before.len() - 3..]);
    assert!(
        stretched
            .iter()
            .all(|gap| *gap > Duration::from_millis(330)),
        "the precondition: the interval was stretched before the loss: {stretched:?}"
    );
    let last = *before.last().expect("reports before the loss");
    let next = times
        .iter()
        .copied()
        .find(|t| *t > last)
        .expect("a report after the loss");
    assert!(
        next - last < Duration::from_millis(300),
        "the report came at the cadence's interval once the packet was missing: {:?} after the last",
        next - last
    );
}
