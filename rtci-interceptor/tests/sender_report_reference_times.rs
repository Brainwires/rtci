//! RFC 3611 section 4.5: LRR is the reference time "received as part of a Receiver Reference
//! Time Report Block from participant SSRC_n" and DLRR "the delay ... between receiving the last
//! Receiver Reference Time Report Block from participant SSRC_n and sending this DLRR Report
//! Block". The legacy sender report interceptor answers each participant's latest reference time
//! in every sender report, not once, until the participant leaves (an RTCP BYE).

use rtci_interceptor::compat::LegacyInterceptor as Interceptor;
use rtci_interceptor::{
    AttributedPacket, Packet, Registry, SenderReportBuilder, Slot, StreamInfo, TaggedPacket,
};
use rtcp::extended_report::{
    DLRRReport, DLRRReportBlock, ExtendedReport, ReceiverReferenceTimeReportBlock,
};
use rtcp::goodbye::Goodbye;
use rtcp::sender_report::SenderReport;
use sansio::Protocol;
use shared::TransportContext;
use std::time::{Duration, Instant};

const SSRC: u32 = 77;
const REMOTE: u32 = 9;

fn info() -> StreamInfo {
    StreamInfo {
        ssrc: SSRC,
        clock_rate: 90000,
        mime_type: "video/VP8".to_string(),
        payload_type: 96,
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
                ssrc: SSRC,
                payload_type: 96,
                sequence_number,
                ..Default::default()
            },
            payload: vec![0u8; 100].into(),
        })),
    }
}

fn rtcp(now: Instant, packets: Vec<Box<dyn rtcp::Packet>>) -> TaggedPacket {
    TaggedPacket {
        now,
        transport: TransportContext::default(),
        message: AttributedPacket::new(Packet::Rtcp(packets)),
    }
}

/// An XR packet from `REMOTE` carrying a receiver reference time.
fn rrtr(now: Instant, ntp_timestamp: u64) -> TaggedPacket {
    rtcp(
        now,
        vec![Box::new(ExtendedReport {
            sender_ssrc: REMOTE,
            reports: vec![Box::new(ReceiverReferenceTimeReportBlock { ntp_timestamp })],
        })],
    )
}

fn chain() -> impl Interceptor {
    Registry::new()
        .with(Slot::SenderReport, SenderReportBuilder::new().build())
        .build()
}

/// Sends a packet at `at` and runs the report timer at `report`: the DLRR sub-blocks of the
/// sender report's compound packet (`None` when no sender report went out).
fn report(
    chain: &mut impl Interceptor,
    at: Instant,
    sequence_number: u16,
    report: Instant,
) -> Option<Vec<DLRRReport>> {
    chain.handle_write(rtp(at, sequence_number)).unwrap();
    while chain.poll_write().is_some() {}
    chain.handle_timeout(report).unwrap();
    let mut answered = None;
    while let Some(tagged) = chain.poll_write() {
        let Packet::Rtcp(packets) = tagged.message.packet else {
            continue;
        };
        if !packets
            .iter()
            .any(|packet| packet.as_any().is::<SenderReport>())
        {
            continue;
        }
        let mut reports = vec![];
        for packet in &packets {
            if let Some(xr) = packet.as_any().downcast_ref::<ExtendedReport>() {
                assert_eq!(SSRC, xr.sender_ssrc);
                for block in &xr.reports {
                    if let Some(dlrr) = block.as_any().downcast_ref::<DLRRReportBlock>() {
                        reports.extend(dlrr.reports.iter().cloned());
                    }
                }
            }
        }
        answered = Some(reports);
    }
    answered
}

fn dlrr(delay: Duration) -> u32 {
    (delay.as_secs_f64() * 65536.0) as u32
}

#[test]
fn every_sender_report_answers_the_latest_reference_time_until_the_participant_leaves() {
    let mut chain = chain();
    chain.bind_local_stream(&info());
    let base = Instant::now();
    let ms = |ms: u64| base + Duration::from_millis(ms);
    let first: u64 = 0x1234_5678_9abc_def0;
    let second: u64 = 0x1234_5679_0000_0000;

    // The timer is armed one interval after the first packet.
    chain.handle_write(rtp(base, 0)).unwrap();
    while chain.poll_write().is_some() {}
    chain.handle_read(rrtr(ms(200), first)).unwrap();
    while chain.poll_read().is_some() {}

    let last_rr = |ntp: u64| (ntp >> 16) as u32;
    assert_eq!(
        Some(vec![DLRRReport {
            ssrc: REMOTE,
            last_rr: last_rr(first),
            dlrr: dlrr(Duration::from_millis(800)),
        }]),
        report(&mut chain, ms(500), 1, ms(1000)),
        "the first report answers the reference time"
    );
    // No new reference time came: the next report answers the same one again, the delay
    // counted to that report.
    assert_eq!(
        Some(vec![DLRRReport {
            ssrc: REMOTE,
            last_rr: last_rr(first),
            dlrr: dlrr(Duration::from_millis(1800)),
        }]),
        report(&mut chain, ms(1500), 2, ms(2000)),
        "a later report answers the latest reference time again"
    );

    // A newer reference time replaces the participant's last one.
    chain.handle_read(rrtr(ms(2300), second)).unwrap();
    while chain.poll_read().is_some() {}
    assert_eq!(
        Some(vec![DLRRReport {
            ssrc: REMOTE,
            last_rr: last_rr(second),
            dlrr: dlrr(Duration::from_millis(700)),
        }]),
        report(&mut chain, ms(2500), 3, ms(3000)),
        "the newer reference time is answered"
    );

    // The participant leaves: nothing more to answer.
    chain
        .handle_read(rtcp(
            ms(3200),
            vec![Box::new(Goodbye {
                sources: vec![REMOTE],
                reason: Default::default(),
            })],
        ))
        .unwrap();
    while chain.poll_read().is_some() {}
    assert_eq!(
        Some(vec![]),
        report(&mut chain, ms(3500), 4, ms(4000)),
        "no DLRR block after the participant's BYE"
    );
}
