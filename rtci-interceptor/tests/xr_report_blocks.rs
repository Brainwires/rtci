//! RFC 3611 report blocks through a chain with the RTCP session: the XR the receiver writes
//! leaves inside the session's compound packets (RFC 3611 section 2: XR is an RTCP packet and
//! follows RFC 3550's rules for them), from the reporting SSRC, for the streams that
//! negotiated it.

mod rtcp_session_common;

use rtci_interceptor::compat::LegacyInterceptor as Interceptor;
use rtci_interceptor::{
    AdaptiveJitterBufferBuilder, JitterBufferBuilder, JitterBufferDiscards, PassThroughInterceptor,
    RTCP_FB_XR, Registry, RtcpSessionControl, Slot, XrReportBuilder,
};
use rtcp::extended_report::{
    ExtendedReport, RLEReportBlock, StatisticsSummaryReportBlock, VoIPMetricsReportBlock,
};
use rtcp_session_common::*;
use sansio::Protocol;
use std::time::Instant;

fn chain_with_xr() -> impl Interceptor {
    Registry::new()
        .with(Slot::RtcpSession, builder().build())
        .with(Slot::ExtendedReports, XrReportBuilder::new().build())
        .build()
}

/// A remote stream that negotiated `a=rtcp-xr:pkt-loss-rle stat-summary=loss` gets both
/// blocks in a compound packet led by a receiver report; a stream that negotiated nothing gets
/// none.
#[test]
fn negotiated_xr_blocks_leave_in_the_sessions_compound_packets() {
    let base = Instant::now();
    let mut chain = chain_with_xr();
    let mut asked = video(200);
    asked
        .rtcp_feedback
        .push(feedback(RTCP_FB_XR, "pkt-loss-rle"));
    asked
        .rtcp_feedback
        .push(feedback(RTCP_FB_XR, "stat-summary=loss"));
    chain.bind_remote_stream(&asked);
    chain.bind_remote_stream(&video(201));
    control(&mut chain, base, RtcpSessionControl::Start);
    for seq in 1..=20u16 {
        if seq == 7 {
            continue;
        }
        let at = base + secs(0.02 * f64::from(seq));
        chain
            .handle_read(rtp(at, 200, seq, u32::from(seq) * 1_800))
            .unwrap();
        chain
            .handle_read(rtp(at, 201, seq, u32::from(seq) * 1_800))
            .unwrap();
    }
    read(&mut chain);

    let sent = run(&mut chain, base + secs(3.0));
    let carrier = sent
        .iter()
        .find(|sent| {
            sent.get::<ExtendedReport>()
                .iter()
                .any(|xr| xr.reports.iter().any(|b| b.as_any().is::<RLEReportBlock>()))
        })
        .expect("an XR with the loss block");
    assert!(carrier.is_compound());
    assert_eq!(Some(REPORTER), carrier.leader());
    assert!(
        carrier
            .get::<ExtendedReport>()
            .iter()
            .all(|xr| xr.sender_ssrc == REPORTER)
    );
    let blocks: Vec<_> = carrier
        .get::<ExtendedReport>()
        .into_iter()
        .flat_map(|xr| xr.reports.iter())
        .collect();
    let loss: Vec<&RLEReportBlock> = blocks
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<RLEReportBlock>())
        .collect();
    assert_eq!(1, loss.len(), "stream 201 asked for nothing");
    assert_eq!(200, loss[0].ssrc);
    assert_eq!((1, 21), (loss[0].begin_seq, loss[0].end_seq));
    assert_eq!(Some(false), loss[0].flags().get(6).copied());
    let summary: Vec<&StatisticsSummaryReportBlock> = blocks
        .iter()
        .filter_map(|b| b.as_any().downcast_ref::<StatisticsSummaryReportBlock>())
        .collect();
    assert_eq!(1, summary[0].lost_packets);
}

/// 20 ms Opus packets (960 ticks at 48 kHz) of stream `ssrc`, `(sequence number, arrival in
/// ms)`, fed in arrival order with the chain's timers run up to each arrival; then the chain
/// runs to `until`. Returns the VoIP Metrics blocks written.
fn voip_blocks(
    chain: &mut impl Interceptor,
    base: Instant,
    ssrc: u32,
    arrivals: &[(u16, u64)],
    until_ms: u64,
) -> Vec<VoIPMetricsReportBlock> {
    let mut sent = vec![];
    for &(seq, at_ms) in arrivals {
        let at = base + secs(at_ms as f64 / 1_000.0);
        sent.extend(run(chain, at));
        chain
            .handle_read(rtp(at, ssrc, seq, u32::from(seq) * 960))
            .unwrap();
        read(chain);
    }
    sent.extend(run(chain, base + secs(until_ms as f64 / 1_000.0)));
    read(chain);
    sent.iter()
        .flat_map(|sent| sent.get::<ExtendedReport>())
        .flat_map(|xr| xr.reports.iter())
        .filter_map(|block| block.as_any().downcast_ref::<VoIPMetricsReportBlock>())
        .cloned()
        .collect()
}

/// Packets 0 to 49 every 20 ms, but 10 arrives 400 ms late (after its turn to be played out
/// passed); 20 comes again after it was played out, and 30 twice in a row.
fn one_late_and_two_copies() -> Vec<(u16, u64)> {
    let mut arrivals: Vec<(u16, u64)> = (0u16..50)
        .filter(|seq| *seq != 10)
        .map(|seq| (seq, u64::from(seq) * 20))
        .collect();
    arrivals.extend([(10, 600), (30, 610), (20, 700)]);
    arrivals.sort_by_key(|(_, at)| *at);
    arrivals
}

/// RFC 3611 section 4.7.1: the VoIP Metrics block's discard rate is "The fraction of RTP data
/// packets from the source that have been discarded since the beginning of reception, due to
/// late or early arrival, under-run or overflow at the receiving jitter buffer", the packets
/// discarded "(excluding duplicate packet discards)" over those expected, times 256; "These
/// fields MUST be populated". With the engine's jitter buffer (either kind) and the XR
/// generator sharing a discard count: packet 10, arriving after its turn, is the one discard
/// of 50 expected (256 / 50: 5); the copies of 20 and 30 are duplicates, not discards. The late
/// packet arrived, so it is not lost either: the loss rate stays 0. Section 4.7.2 counts it in
/// the gap density, whose packets are those "either lost or discarded".
#[test]
fn the_discard_rate_is_the_jitter_buffers_discards_over_the_packets_expected() {
    let xr = |discards: &JitterBufferDiscards| {
        XrReportBuilder::new()
            .with_formats(["voip-metrics"])
            .with_jitter_buffer_discards(discards)
            .build()
    };
    for adaptive in [false, true] {
        let base = Instant::now();
        let discards = JitterBufferDiscards::new();
        let registry = Registry::new().with(Slot::ExtendedReports, xr(&discards));
        let jitter_buffer_slot = |registry: Registry| {
            if adaptive {
                registry.with(
                    Slot::JitterBuffer,
                    PassThroughInterceptor::new().with(
                        AdaptiveJitterBufferBuilder::new()
                            .with_discard_count(&discards)
                            .build(),
                    ),
                )
            } else {
                registry.with(
                    Slot::JitterBuffer,
                    JitterBufferBuilder::new()
                        .with_discard_count(&discards)
                        .build(),
                )
            }
        };
        let mut chain = jitter_buffer_slot(registry).build();
        chain.bind_remote_stream(&audio(300));
        let blocks = voip_blocks(&mut chain, base, 300, &one_late_and_two_copies(), 1_500);
        assert_eq!(1, discards.discarded(300), "adaptive {adaptive}");
        let first = blocks.first().expect("a VoIP Metrics block");
        assert_eq!(300, first.ssrc);
        assert_eq!(
            (5, 0),
            (first.discard_rate, first.loss_rate),
            "adaptive {adaptive}: one discard of 50 expected, nothing lost"
        );
        // Section 4.7.2: the gap density is the fraction of the gaps' packets "either lost or
        // discarded"; the discard alone, with no burst, is the gap's (1 of 50: 5).
        assert_eq!(
            (5, 0),
            (first.gap_density, first.burst_density),
            "adaptive {adaptive}: the discard is in the gap metrics"
        );
    }
}
