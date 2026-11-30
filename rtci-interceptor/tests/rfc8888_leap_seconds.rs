//! RFC 7164 section 5 and RFC 8888 report timestamps: "generating or using NTP timestamps
//! during the entire last second of a day on which a positive leap second has been scheduled
//! SHOULD be avoided", one assumed at the end of every month (section 5.1).
//!
//! The RFC form is a setting (`Rfc8888Builder::with_leap_second_window`,
//! `CongestionControlBuilder::with_leap_second_window`; `StrictRfc` turns both on): no report
//! is generated in the two seconds around a month end, and a received report stamped there
//! gives loss and arrival but no arrival time. The default keeps the reports flowing, since two
//! seconds without them cut the sender's rate: measured in
//! `congestion_control_limits.rs::two_seconds_without_feedback_cut_the_target`.

use rtci_interceptor::{
    AttributedPacket, BandwidthEstimator, CongestionControlBuilder, Interceptor, Packet,
    PacketReport, RTCPFeedback, Registry, Rfc8888Builder, Slot, StreamInfo, TaggedPacket,
};
use rtcp::transport_feedbacks::cc_feedback_report::{
    CcFeedbackMetricBlock, CcFeedbackReport, CcFeedbackReportBlock, Ecn,
};
use sansio::Protocol;
use shared::TransportContext;
use shared::time::{SystemInstant, near_leap_second};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SSRC: u32 = 1000;
const REMOTE: u32 = 0x5E5E_5E5E;

/// 2026-12-31 23:59:59 UTC, the last second of a month, as seconds since the Unix epoch.
const LAST_SECOND: u64 = 1_798_761_599;

fn negotiated() -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        clock_rate: 90_000,
        payload_type: 96,
        rtcp_feedback: vec![RTCPFeedback {
            typ: "ack".to_owned(),
            parameter: "ccfb".to_owned(),
        }],
        ..Default::default()
    }
}

fn tagged(now: Instant, packet: Packet) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(packet),
    }
}

fn rtp(sequence_number: u16) -> Packet {
    Packet::Rtp(rtp::Packet {
        header: rtp::header::Header {
            version: 2,
            payload_type: 96,
            sequence_number,
            ssrc: SSRC,
            ..Default::default()
        },
        payload: vec![0u8; 100].into(),
    })
}

/// A feedback receiver whose clock reads 23:59:55 on the last day of a month at `base`, fed a
/// packet every 20 ms for ten seconds. Returns, per report, the instant it left (since `base`),
/// the full NTP time it was built at, and the sequence numbers it says arrived.
fn reports_across_a_month_end(avoided: bool) -> Vec<(Duration, u64, Vec<u16>)> {
    let base = Instant::now();
    let anchor = SystemInstant::at(base, Duration::from_secs(LAST_SECOND - 4));
    let mut chain = Registry::new()
        .with(
            Slot::Rfc8888,
            Rfc8888Builder::new()
                .with_interval(Duration::from_millis(100))
                .with_adaptive_interval(false)
                .with_wall_clock(anchor)
                .with_leap_second_window(avoided)
                .build(),
        )
        .build();
    chain.bind_remote_stream(&negotiated());
    let mut reports = Vec::new();
    for step in 0..500u32 {
        let now = base + Duration::from_millis(20) * step;
        chain.handle_timeout(now).unwrap();
        chain.handle_read(tagged(now, rtp(step as u16))).unwrap();
        while chain.poll_read().is_some() {}
        chain.handle_timeout(now).unwrap();
        while let Some(out) = chain.poll_write() {
            let Packet::Rtcp(packets) = out.message.packet else {
                continue;
            };
            for packet in packets {
                if let Some(report) = packet.as_any().downcast_ref::<CcFeedbackReport>() {
                    let arrived: Vec<u16> = report
                        .report_blocks
                        .iter()
                        .flat_map(|block| {
                            block
                                .metric_blocks
                                .iter()
                                .enumerate()
                                .filter(|(_, metric)| metric.received)
                                .map(|(i, _)| block.begin_sequence.wrapping_add(i as u16))
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    reports.push((out.now - base, anchor.ntp(out.now), arrived));
                }
            }
        }
    }
    reports
}

/// The RFC form: no report is generated in the two seconds around the month end, and every
/// packet that arrived meanwhile is reported in the first report after them. The default
/// reports there as everywhere else.
#[test]
fn with_the_setting_no_report_is_generated_near_a_leap_second() {
    let avoided = reports_across_a_month_end(true);
    assert!(
        avoided.iter().all(|(_, ntp, _)| !near_leap_second(*ntp)),
        "no report in the window: {:?}",
        avoided
            .iter()
            .filter(|(_, ntp, _)| near_leap_second(*ntp))
            .map(|(at, _, _)| at)
            .collect::<Vec<_>>()
    );
    // Before and after the window reports go on (precondition: the clock is where the test
    // puts it).
    assert!(
        avoided
            .iter()
            .any(|(at, _, _)| *at < Duration::from_secs(4))
    );
    assert!(
        avoided
            .iter()
            .any(|(at, _, _)| *at > Duration::from_secs(6))
    );
    // Every packet of the ten seconds but the last few (not yet due) is reported once, those
    // of the window included.
    let mut reported: Vec<u16> = avoided.iter().flat_map(|(_, _, s)| s.clone()).collect();
    reported.sort_unstable();
    reported.dedup();
    let window: Vec<u16> = (200..300).collect();
    assert!(
        window.iter().all(|s| reported.contains(s)),
        "the packets of the window are reported after it"
    );

    let default = reports_across_a_month_end(false);
    let in_window = default
        .iter()
        .filter(|(_, ntp, _)| near_leap_second(*ntp))
        .count();
    assert!(
        in_window >= 15,
        "the default reports through the window ({in_window} reports there)"
    );
}

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<PacketReport>>>);

impl BandwidthEstimator for Seen {
    fn on_reports(&mut self, _now: Instant, reports: &[PacketReport]) {
        self.0.lock().unwrap().extend_from_slice(reports);
    }
    fn target_bitrate(&self) -> f64 {
        1_000_000.0
    }
}

/// What the estimator hears of four packets reported received in one RFC 8888 report stamped
/// at `stamped` seconds since the Unix epoch (plus half a second), read by a sender whose own
/// clock reads the same: per packet, (arrived, has an arrival time).
fn heard(avoided: bool, stamped: u64) -> Vec<(bool, bool)> {
    let base = Instant::now();
    let anchor = SystemInstant::at(base, Duration::from_millis(stamped * 1000 + 400));
    let seen = Seen::default();
    let mut chain = Registry::new()
        .with(
            Slot::CongestionControl,
            CongestionControlBuilder::new(seen.clone())
                .with_wall_clock(anchor)
                .with_leap_second_window(avoided)
                .build(),
        )
        .build();
    chain.bind_local_stream(&negotiated());
    for index in 0..4u16 {
        chain
            .handle_write(tagged(
                base + Duration::from_millis(u64::from(index) * 10),
                rtp(10 + index),
            ))
            .unwrap();
        while chain.poll_write().is_some() {}
    }
    let report_timestamp =
        (SystemInstant::unix2ntp(Duration::from_millis(stamped * 1000 + 500)) >> 16) as u32;
    let report = CcFeedbackReport {
        sender_ssrc: REMOTE,
        report_blocks: vec![CcFeedbackReportBlock {
            media_ssrc: SSRC,
            begin_sequence: 10,
            metric_blocks: vec![
                CcFeedbackMetricBlock {
                    received: true,
                    ecn: Ecn::NotEct,
                    arrival_time_offset: 10,
                };
                4
            ],
        }],
        report_timestamp,
    };
    chain
        .handle_read(tagged(
            base + Duration::from_millis(100),
            Packet::Rtcp(vec![Box::new(report)]),
        ))
        .unwrap();
    while chain.poll_read().is_some() {}
    let reports = seen.0.lock().unwrap();
    reports
        .iter()
        .map(|r| (r.arrived, r.arrival.is_some()))
        .collect()
}

/// The RFC form at the receiver of feedback: a report stamped 23:59:59.5 on the last day of a
/// month tells the estimator which packets arrived, without arrival times; outside the window,
/// and with the default, the arrival times are there.
#[test]
fn with_the_setting_a_report_stamped_near_a_leap_second_gives_no_arrival_times() {
    assert_eq!(
        heard(true, LAST_SECOND),
        vec![(true, false); 4],
        "received, no timing"
    );
    assert_eq!(
        heard(true, LAST_SECOND - 10),
        vec![(true, true); 4],
        "outside the window the report is used whole"
    );
    assert_eq!(
        heard(false, LAST_SECOND),
        vec![(true, true); 4],
        "the default uses the report whole"
    );
}
