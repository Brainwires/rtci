//! RFC 3611 section 4: the report blocks a receiver writes about each source.

use super::*;
use crate::stream_info::RTCPFeedback;
use bytes::Bytes;
use rtcp::extended_report::VoIPMetricsReportBlock;

const SSRC: u32 = 0x0A0B_0C0D;

fn stream(formats: &[&str]) -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        clock_rate: 8_000,
        rtcp_feedback: formats
            .iter()
            .map(|format| RTCPFeedback {
                typ: RTCP_FB_XR.to_owned(),
                parameter: (*format).to_owned(),
            })
            .collect(),
        ..Default::default()
    }
}

fn interceptor(formats: &[&str]) -> XrReportInterceptor {
    let mut xr = XrReportBuilder::new().with_sender_ssrc(1).build();
    xr.bind_remote_stream(&stream(formats));
    xr
}

fn rtp(now: Instant, seq: u16, timestamp: u32) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtp(rtp::Packet {
            header: rtp::header::Header {
                version: 2,
                payload_type: 0,
                sequence_number: seq,
                timestamp,
                ssrc: SSRC,
                ..Default::default()
            },
            payload: Bytes::from_static(&[0; 160]),
        })),
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Feeds packets `(seq, arrival offset in ms)` at 160 ticks (20 ms) per sequence number.
fn feed(xr: &mut XrReportInterceptor, base: Instant, packets: &[(u16, u64)], first_seq: u16) {
    for (seq, at) in packets {
        let timestamp = u32::from(seq.wrapping_sub(first_seq)) * 160;
        xr.handle_read(rtp(base + ms(*at), *seq, timestamp))
            .unwrap();
        while xr.poll_read().is_some() {}
    }
}

/// The XR written at `at`, if any.
fn report(xr: &mut XrReportInterceptor, at: Instant) -> Option<ExtendedReport> {
    xr.handle_timeout(at).unwrap();
    let written = xr.poll_write()?;
    match written.message.packet {
        Packet::Rtcp(mut packets) => {
            let packet = packets.remove(0);
            Some(
                packet
                    .as_any()
                    .downcast_ref::<ExtendedReport>()
                    .expect("an XR")
                    .clone(),
            )
        }
        Packet::Rtp(_) => panic!("RTP written"),
    }
}

fn block<T: 'static + Clone>(report: &ExtendedReport) -> Vec<T> {
    report
        .reports
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<T>().cloned())
        .collect()
}

/// Packets 10 to 19 at 20 ms each, 13 and 15 lost.
fn ten_with_two_lost() -> Vec<(u16, u64)> {
    (10u16..20)
        .filter(|seq| *seq != 13 && *seq != 15)
        .map(|seq| (seq, u64::from(seq - 10) * 20))
        .collect()
}

/// RFC 3611 section 5.1: "participants SHOULD NOT send XR blocks other than the ones
/// indicated by the parameters": a stream that negotiated none gets none.
#[test]
fn a_stream_that_negotiated_no_xr_format_gets_no_block() {
    let base = Instant::now();
    let mut xr = interceptor(&[]);
    feed(&mut xr, base, &ten_with_two_lost(), 10);
    assert!(report(&mut xr, base + ms(1_000)).is_none());
    assert_eq!(None, xr.poll_timeout());
}

/// RFC 3611 section 4.1: one bit per sequence number of `begin_seq..end_seq`, 1 for a packet
/// that arrived; the next block starts where this one ended.
#[test]
fn the_loss_rle_block_marks_each_sequence_number_received_or_not() {
    let base = Instant::now();
    let mut xr = interceptor(&["pkt-loss-rle"]);
    feed(&mut xr, base, &ten_with_two_lost(), 10);
    let report = report(&mut xr, base + ms(1_000)).expect("an XR");
    assert_eq!(1, report.sender_ssrc);
    let loss = block::<RLEReportBlock>(&report);
    assert_eq!(1, loss.len());
    assert!(loss[0].is_loss_rle);
    assert_eq!(SSRC, loss[0].ssrc);
    assert_eq!((10, 20), (loss[0].begin_seq, loss[0].end_seq));
    let mut expected = vec![true; 10];
    expected[3] = false;
    expected[5] = false;
    assert_eq!(expected, loss[0].flags());

    feed(&mut xr, base, &[(20, 1_010), (21, 1_030)], 10);
    let next = self::report(&mut xr, base + ms(2_000)).expect("an XR");
    let loss = block::<RLEReportBlock>(&next);
    assert_eq!((20, 22), (loss[0].begin_seq, loss[0].end_seq));
}

/// RFC 3611 section 4.1 and Appendix A.1: across the 16-bit wrap the range runs on; a
/// sequence number 32,768 behind is taken as behind, not ahead with a rollover.
#[test]
fn the_reported_range_runs_across_the_sequence_number_wrap() {
    let base = Instant::now();
    let mut xr = interceptor(&["pkt-loss-rle"]);
    feed(
        &mut xr,
        base,
        &[(65_534, 0), (65_535, 20), (1, 60), (2, 80)],
        65_534,
    );
    let report = report(&mut xr, base + ms(1_000)).expect("an XR");
    let loss = block::<RLEReportBlock>(&report);
    assert_eq!((65_534, 3), (loss[0].begin_seq, loss[0].end_seq));
    assert_eq!(vec![true, true, false, true, true], loss[0].flags());
}

/// RFC 3611 section 4.2: the Duplicate RLE block marks the sequence numbers that arrived more
/// than once.
#[test]
fn duplicates_are_marked_in_the_duplicate_rle_block() {
    let base = Instant::now();
    let mut xr = interceptor(&["pkt-dup-rle"]);
    feed(&mut xr, base, &[(1, 0), (2, 20), (2, 25), (3, 40)], 1);
    let report = report(&mut xr, base + ms(1_000)).expect("an XR");
    let duplicates = block::<RLEReportBlock>(&report);
    assert!(!duplicates[0].is_loss_rle);
    assert_eq!(vec![false, true, false], duplicates[0].flags());
}

/// RFC 3611 section 4.3: "At least one packet MUST have been received for each sequence
/// number reported upon in this block", so a range with losses takes one block per run of
/// received packets; and of duplicates "any time other than the earliest MUST NOT be
/// reported". Receipt times are in RTP timestamp units, 20 ms apart at 8 kHz.
#[test]
fn receipt_times_cover_only_received_runs_and_the_earliest_copy() {
    let base = Instant::now();
    let mut xr = interceptor(&["pkt-rcpt-times"]);
    let mut packets = ten_with_two_lost();
    // A late copy of 11, 500 ms after the first.
    packets.push((11, 520));
    feed(&mut xr, base, &packets, 10);
    let report = report(&mut xr, base + ms(1_000)).expect("an XR");
    let blocks = block::<PacketReceiptTimesReportBlock>(&report);
    let ranges: Vec<(u16, u16)> = blocks.iter().map(|b| (b.begin_seq, b.end_seq)).collect();
    assert_eq!(vec![(10, 13), (14, 15), (16, 20)], ranges);
    let first = &blocks[0].receipt_time;
    assert_eq!(3, first.len());
    assert_eq!(
        160,
        first[1].wrapping_sub(first[0]),
        "11 is reported at its first arrival"
    );
    assert_eq!(160, first[2].wrapping_sub(first[1]));
    assert_eq!(
        4 * 160,
        blocks[1].receipt_time[0].wrapping_sub(first[0]),
        "14 arrived 80 ms after 10"
    );
}

/// RFC 3611 section 4.6: the counts of lost and duplicate packets of the range, and the
/// minimum, maximum, mean and deviation of the relative transit time between consecutive
/// packets; the TTL cannot be measured here, so ToH says it is not reported even when asked.
#[test]
fn the_statistics_summary_counts_loss_duplicates_and_transit_jitter() {
    let base = Instant::now();
    let mut xr = interceptor(&["stat-summary=loss,dup,jitt,TTL"]);
    // 1 to 5 every 20 ms, 4 arriving 10 ms late, a copy of 2, and 6 missing before 7.
    feed(
        &mut xr,
        base,
        &[
            (1, 0),
            (2, 20),
            (2, 21),
            (3, 40),
            (4, 70),
            (5, 80),
            (7, 120),
        ],
        1,
    );
    let report = report(&mut xr, base + ms(1_000)).expect("an XR");
    let summary = block::<StatisticsSummaryReportBlock>(&report);
    let summary = &summary[0];
    assert!(summary.loss_reports && summary.duplicate_reports && summary.jitter_reports);
    assert_eq!(TTLorHopLimitType::Missing, summary.ttl_or_hop_limit);
    assert_eq!((1, 8), (summary.begin_seq, summary.end_seq));
    assert_eq!(1, summary.lost_packets);
    assert_eq!(1, summary.dup_packets);
    // Transit differences in ticks: 0 (2), 0 (3), 80 (4 late), 80 (5 back), 0 (7).
    assert_eq!(0, summary.min_jitter);
    assert_eq!(80, summary.max_jitter);
    assert_eq!(32, summary.mean_jitter);
    assert_eq!(39, summary.dev_jitter);
    assert_eq!(0, summary.max_ttl_or_hl);
}

/// RFC 3611 section 4.6: a field the signalling did not ask for carries no report.
#[test]
fn the_statistics_summary_reports_only_the_fields_asked_for() {
    let base = Instant::now();
    let mut xr = interceptor(&["stat-summary=loss"]);
    feed(&mut xr, base, &ten_with_two_lost(), 10);
    let report = report(&mut xr, base + ms(1_000)).expect("an XR");
    let summary = &block::<StatisticsSummaryReportBlock>(&report)[0];
    assert!(summary.loss_reports);
    assert!(!summary.duplicate_reports && !summary.jitter_reports);
    assert_eq!(2, summary.lost_packets);
    assert_eq!(0, summary.max_jitter);
}

/// RFC 3611 section 4.7: the loss rate since the beginning of reception, the burst and gap
/// metrics, the round trip delay once there is an estimate, the end system delay 0 when
/// unknown, a constant non-zero Gmin and the jitter buffer the application described; the
/// rates and densities are zero before anything was lost.
#[test]
fn voip_metrics_are_populated_from_the_reception() {
    let base = Instant::now();
    let mut xr = XrReportBuilder::new()
        .with_formats(["voip-metrics"])
        .with_jitter_buffer(JitterBufferMetrics {
            adaptive: Some(true),
            rate: 4,
            nominal_ms: 40,
            maximum_ms: 120,
            absolute_maximum_ms: 200,
        })
        .build();
    xr.bind_remote_stream(&stream(&[]));
    let clean: Vec<(u16, u64)> = (0u16..50).map(|seq| (seq, u64::from(seq) * 20)).collect();
    feed(&mut xr, base, &clean, 0);
    let first = report(&mut xr, base + ms(1_000)).expect("an XR");
    let first = &block::<VoIPMetricsReportBlock>(&first)[0];
    assert_eq!(0, first.loss_rate);
    assert_eq!(0, first.discard_rate);
    assert_eq!((0, 0), (first.burst_density, first.gap_density));
    assert_eq!(0, first.burst_duration);
    assert_eq!(1_000, first.gap_duration, "50 packets of 20 ms");
    assert_eq!(0, first.round_trip_delay, "no estimate yet");
    assert_eq!(0, first.end_system_delay);
    assert_eq!(16, first.gmin);
    assert_eq!(0b0011_0100, first.rx_config, "adaptive, rate 4");
    assert_eq!(
        (40, 120, 200),
        (first.jb_nominal, first.jb_maximum, first.jb_abs_max)
    );
    assert_eq!(127, first.mos_lq, "not available");

    // The RTCP session measures a round trip time.
    xr.handle_read(TaggedPacket {
        now: base + ms(1_100),
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(vec![])).with(crate::Attribute::Custom(
            std::sync::Arc::new(RtcpSessionEvent::RoundTripTime {
                ssrc: 9,
                rtt: ms(87),
            }),
        )),
    })
    .unwrap();
    while xr.poll_read().is_some() {}
    // 50 to 99 with a burst: 60, 61 and 63 lost.
    let lossy: Vec<(u16, u64)> = (50u16..100)
        .filter(|seq| ![60, 61, 63].contains(seq))
        .map(|seq| (seq, u64::from(seq) * 20))
        .collect();
    feed(&mut xr, base, &lossy, 0);
    let second = report(&mut xr, base + ms(2_000)).expect("an XR");
    let second = &block::<VoIPMetricsReportBlock>(&second)[0];
    assert_eq!(87, second.round_trip_delay);
    assert_eq!(16, second.gmin, "Gmin is constant across the session");
    // 3 lost of 100 expected since the beginning: 7.68, integer part 7.
    assert_eq!(7, second.loss_rate);
    // One burst, 60 to 63: 3 of 4 lost.
    assert_eq!(192, second.burst_density);
    assert_eq!(80, second.burst_duration);
    assert_eq!(0, second.gap_density);
    assert_eq!(960, second.gap_duration, "96 packets in two gaps");
}

/// RFC 3611 section 5.1: `pkt-loss-rle=<size>` is the largest size the block should have;
/// thinning brings it under (section 4.1).
#[test]
fn a_signalled_size_thins_the_block_until_it_fits() {
    let base = Instant::now();
    let mut xr = interceptor(&["pkt-loss-rle=16"]);
    // Every odd sequence number lost: at full resolution a bit vector each 15 packets.
    let packets: Vec<(u16, u64)> = (0u16..100)
        .filter(|seq| seq % 2 == 0)
        .map(|seq| (seq, u64::from(seq) * 20))
        .collect();
    feed(&mut xr, base, &packets, 0);
    let report = report(&mut xr, base + ms(3_000)).expect("an XR");
    let loss = &block::<RLEReportBlock>(&report)[0];
    assert!(loss.marshal_size() <= 16, "{loss:?}");
    assert_eq!(1, loss.t);
    assert!(
        loss.flags().iter().all(|f| *f),
        "the even numbers all arrived"
    );
}

/// RFC 3611 section 4.3: receipt times are in the stream's RTP timestamp clock and "the first
/// receipt time value SHOULD also be chosen at random". Receivers fed the same packets at the
/// same instants report first receipt times that differ, and keep 160 ticks (20 ms at 8 kHz)
/// between consecutive packets.
#[test]
fn the_first_receipt_time_is_random() {
    let base = Instant::now();
    let firsts: Vec<u32> = (0..64)
        .map(|_| {
            let mut xr = interceptor(&["pkt-rcpt-times"]);
            feed(&mut xr, base, &[(10, 0), (11, 20)], 10);
            let report = report(&mut xr, base + ms(1_000)).expect("an XR");
            let blocks = block::<PacketReceiptTimesReportBlock>(&report);
            let times = &blocks[0].receipt_time;
            assert_eq!(160, times[1].wrapping_sub(times[0]));
            times[0]
        })
        .collect();
    let distinct: std::collections::HashSet<u32> = firsts.iter().copied().collect();
    assert_eq!(distinct.len(), firsts.len(), "{firsts:?}");
}

/// RFC 3611 section 4.7.4: "signal level ... measured only for packets containing speech
/// energy" and "noise level ... measured during periods of silence", in dBm0, 127 when not
/// available. From the RFC 6464 audio level the stream carries: 30 packets with voice at 20
/// -dBov and 20 without it at 70 -dBov give a signal level of -17 dBm0 and a noise level of
/// -67; a stream without the extension reports both as 127. RERL and the call quality
/// figures (section 4.7.5) are the application's: 127.
#[test]
fn voip_metrics_carry_the_signal_and_noise_levels_of_the_audio_level_extension() {
    use rtp::extension::audio_level_extension::AudioLevelExtension;
    use shared::marshal::Marshal;
    let base = Instant::now();
    let levels = |with_extension: bool| {
        let mut xr = XrReportBuilder::new()
            .with_formats(["voip-metrics"])
            .build();
        let mut info = stream(&[]);
        if with_extension {
            info.rtp_header_extensions = vec![crate::RTPHeaderExtension {
                uri: rtp::extension::AUDIO_LEVEL_URI.to_owned(),
                id: 3,
            }];
        }
        xr.bind_remote_stream(&info);
        for seq in 0u16..50 {
            let mut packet = rtp(base + ms(u64::from(seq) * 20), seq, u32::from(seq) * 160);
            if let Packet::Rtp(rtp_packet) = &mut packet.message.packet {
                let voice = seq < 30;
                let level = AudioLevelExtension {
                    level: if voice { 20 } else { 70 },
                    voice,
                };
                rtp_packet
                    .header
                    .set_extension(3, level.marshal().unwrap().freeze())
                    .unwrap();
            }
            xr.handle_read(packet).unwrap();
            while xr.poll_read().is_some() {}
        }
        let report = report(&mut xr, base + ms(1_000)).expect("an XR");
        let block = &block::<VoIPMetricsReportBlock>(&report)[0];
        (
            block.signal_level as i8,
            block.noise_level as i8,
            block.rerl,
            block.rfactor,
        )
    };
    assert_eq!((-17, -67, 127, 127), levels(true));
    assert_eq!((127, 127, 127, 127), levels(false));
}

/// RFC 3611 section 7: "applications SHOULD place an upper limit on the size of the XR report
/// blocks they employ", which thinning (section 4.1) makes possible. Without a size in the
/// `xr-format`, 4,000 sequence numbers with every other one lost would take a Loss RLE block
/// of about 540 octets, and 2,000 received in a row a Packet Receipt Times block of 8,012:
/// each is thinned to [`DEFAULT_MAX_BLOCK_SIZE`] and still covers the whole range.
#[test]
fn without_a_signalled_size_the_per_packet_blocks_keep_to_the_default_limit() {
    let base = Instant::now();
    let mut xr = interceptor(&["pkt-loss-rle", "pkt-rcpt-times"]);
    let lossy: Vec<(u16, u64)> = (0u16..4_000)
        .filter(|seq| seq % 2 == 0)
        .map(|seq| (seq, u64::from(seq) * 20))
        .collect();
    feed(&mut xr, base, &lossy, 0);
    let first = report(&mut xr, base + ms(80_000)).expect("an XR");
    let loss = &block::<RLEReportBlock>(&first)[0];
    // Precondition: unthinned, the block is over the limit.
    let full = RLEReportBlock::from_flags(
        true,
        SSRC,
        0,
        3_999,
        0,
        &(0u16..3_999).map(|seq| seq % 2 == 0).collect::<Vec<_>>(),
    );
    assert!(
        full.marshal_size() > DEFAULT_MAX_BLOCK_SIZE,
        "{}",
        full.marshal_size()
    );
    assert_eq!(
        (0, 3_999),
        (loss.begin_seq, loss.end_seq),
        "the whole range"
    );
    assert!(loss.t > 0, "thinned: {loss:?}");
    assert!(
        loss.marshal_size() <= DEFAULT_MAX_BLOCK_SIZE,
        "{}",
        loss.marshal_size()
    );

    let clean: Vec<(u16, u64)> = (4_000u16..6_000)
        .map(|seq| (seq, 80_000 + u64::from(seq - 4_000) * 20))
        .collect();
    feed(&mut xr, base, &clean, 0);
    let second = report(&mut xr, base + ms(130_000)).expect("an XR");
    let times = block::<PacketReceiptTimesReportBlock>(&second);
    assert_eq!(1, times.len(), "one run of received packets");
    assert_eq!((4_000, 6_000), (times[0].begin_seq, times[0].end_seq));
    assert!(times[0].t > 0, "thinned");
    assert!(
        times[0].marshal_size() <= DEFAULT_MAX_BLOCK_SIZE,
        "{}",
        times[0].marshal_size()
    );
}

/// RFC 3611 sections 5.1 and 7: of the stream's signalled size and the builder's limit the
/// smaller one holds.
#[test]
fn the_smaller_of_the_signalled_size_and_the_limit_holds() {
    let base = Instant::now();
    let packets: Vec<(u16, u64)> = (0u16..4_000)
        .filter(|seq| seq % 2 == 0)
        .map(|seq| (seq, u64::from(seq) * 20))
        .collect();
    let size = |builder: XrReportBuilder, format: &str| {
        let mut xr = builder.with_sender_ssrc(1).build();
        xr.bind_remote_stream(&stream(&[format]));
        feed(&mut xr, base, &packets, 0);
        let report = report(&mut xr, base + ms(80_000)).expect("an XR");
        block::<RLEReportBlock>(&report)[0].marshal_size()
    };
    assert!(size(XrReportBuilder::new(), "pkt-loss-rle=64") <= 64);
    assert!(
        size(
            XrReportBuilder::new().with_max_block_size(64),
            "pkt-loss-rle=1000"
        ) <= 64
    );
    let raised = size(
        XrReportBuilder::new().with_max_block_size(4_096),
        "pkt-loss-rle",
    );
    assert!(
        raised > DEFAULT_MAX_BLOCK_SIZE && raised <= 4_096,
        "a raised limit is the limit: {raised}"
    );
}

/// RFC 3611 section 4.7.5: R factor, external R factor, MOS-LQ and MOS-CQ "SHOULD be
/// provided". They come from the application's call quality model, through the handle: the
/// figures it gives for a stream are in that stream's next VoIP Metrics block; a value
/// outside the field's range is sent as 127 (it "MUST not be sent"), and so is everything
/// once cleared, as before any was given.
#[test]
fn the_call_quality_the_application_gives_is_in_the_voip_metrics_block() {
    use shared::marshal::Marshal;
    let base = Instant::now();
    let handle = XrReportHandle::new();
    let mut xr = XrReportBuilder::new()
        .with_formats(["voip-metrics"])
        .build_with_handle(&handle);
    xr.bind_remote_stream(&stream(&[]));
    let mut next = 0u16;
    let mut quality = |xr: &mut XrReportInterceptor, at: u64| {
        let packets: Vec<(u16, u64)> = (next..next + 10)
            .map(|seq| (seq, at - 1_000 + u64::from(seq - next) * 20))
            .collect();
        next += 10;
        feed(xr, base, &packets, 0);
        let report = report(xr, base + ms(at)).expect("an XR");
        report.marshal().expect("the XR is sent");
        let block = &block::<VoIPMetricsReportBlock>(&report)[0];
        (block.rfactor, block.ext_rfactor, block.mos_lq, block.mos_cq)
    };
    assert_eq!(
        (127, 127, 127, 127),
        quality(&mut xr, 1_000),
        "nothing given"
    );

    handle.set_call_quality(
        SSRC,
        CallQuality {
            r_factor: Some(88),
            external_r_factor: Some(93),
            mos_lq: Some(41),
            mos_cq: Some(40),
        },
    );
    assert_eq!((88, 93, 41, 40), quality(&mut xr, 2_000));

    handle.set_call_quality(
        SSRC,
        CallQuality {
            r_factor: Some(101),
            external_r_factor: None,
            mos_lq: Some(9),
            mos_cq: Some(51),
        },
    );
    assert_eq!(
        (127, 127, 127, 127),
        quality(&mut xr, 3_000),
        "out of range"
    );

    handle.set_call_quality(
        SSRC,
        CallQuality {
            r_factor: Some(0),
            mos_lq: Some(10),
            mos_cq: Some(50),
            ..Default::default()
        },
    );
    assert_eq!(
        (0, 127, 10, 50),
        quality(&mut xr, 4_000),
        "the ends of the ranges"
    );

    handle.clear_call_quality(SSRC);
    assert_eq!(None, handle.call_quality(SSRC));
    assert_eq!((127, 127, 127, 127), quality(&mut xr, 5_000), "cleared");
}

/// RFC 3611 section 4.7.1: "a receiver MAY categorize late-arriving packets as lost. The
/// degree of lateness that triggers a loss SHOULD be significantly greater than that which
/// triggers a discard." A jitter buffer discards a packet once its turn to be played out has
/// passed (120 ms with the engine's default depth); here a packet counts as lost only while it
/// has not come at all. Packet 10 misses the first report (loss 1 of 50: 5) and arrives a
/// second late: the loss rate since the beginning of reception takes it back (0 of 100).
#[test]
fn a_packet_reported_lost_that_arrives_late_is_no_longer_counted_lost() {
    let base = Instant::now();
    let mut xr = XrReportBuilder::new()
        .with_formats(["voip-metrics"])
        .build();
    xr.bind_remote_stream(&stream(&[]));
    let first: Vec<(u16, u64)> = (0u16..50)
        .filter(|seq| *seq != 10)
        .map(|seq| (seq, u64::from(seq) * 20))
        .collect();
    feed(&mut xr, base, &first, 0);
    let report1 = report(&mut xr, base + ms(1_000)).expect("an XR");
    assert_eq!(5, block::<VoIPMetricsReportBlock>(&report1)[0].loss_rate);

    let mut second: Vec<(u16, u64)> = vec![(10, 1_200)];
    second.extend((50u16..100).map(|seq| (seq, u64::from(seq) * 20)));
    second.sort_by_key(|(_, at)| *at);
    feed(&mut xr, base, &second, 0);
    let report2 = report(&mut xr, base + ms(2_000)).expect("an XR");
    let metrics = &block::<VoIPMetricsReportBlock>(&report2)[0];
    assert_eq!(0, metrics.loss_rate, "10 arrived: nothing of 100 is lost");
    assert_eq!(
        0, metrics.discard_rate,
        "no jitter buffer shares its discards"
    );
}
